//! Pure `#![no_std]` Mailbox, Hold-Lease, Crash-Dedup, and Turn-Boundary Steering state.
//!
//! All timing is expressed in monotonic milliseconds (`now_ms: u64`) supplied by the host,
//! keeping the state machine 100% deterministic across OS, MCU/RTOS, Browser WASM, and EVM.

use alloc::collections::BTreeSet;
use alloc::{format, string::String, vec::Vec};

use anix_proto::ir::MediaAttachment;
use anix_proto::maildir::MaildirEnvelope;
use serde::{Deserialize, Serialize};

/// Active lease registered via `CtlFrame::Hold` preventing idle exit until released or expired.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveHold {
    pub id: String,
    pub deadline_ms: u64,
    pub label: Option<String>,
}

/// Reason a hold lease was released.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldReleaseReason {
    CtlRelease,
    InReplyTo,
}

impl HoldReleaseReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CtlRelease => "ctl_release",
            Self::InReplyTo => "in_reply_to",
        }
    }
}

/// Details of a released hold lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldRelease {
    pub id: String,
    pub label: Option<String>,
    pub reason: HoldReleaseReason,
}

/// Outcome of enqueueing a single inbound [`MaildirEnvelope`].
#[derive(Debug, Clone, Default)]
pub struct EnqueueOutcome {
    pub accepted: bool,
    pub duplicate: bool,
    pub released_hold: Option<HoldRelease>,
    pub compact_requested: bool,
}

/// Coalesced batch drained from the mailbox at a safe turn/cycle boundary.
#[derive(Debug, Clone)]
pub struct DrainedBatch {
    pub combined_body: String,
    pub media: Vec<MediaAttachment>,
    pub message_ids: Vec<String>,
    /// Pairs of `(reply_to_endpoint, message_id)` that requested synchronous replies.
    pub reply_targets: Vec<(String, String)>,
    pub compact_requested: bool,
    pub count: usize,
}

/// Transport-independent mailbox & lease coordinator owned by [`crate::AgentKernel`].
#[derive(Debug, Default, Clone)]
pub struct MailboxState {
    pending: Vec<MaildirEnvelope>,
    pending_ids: BTreeSet<String>,
    active_holds: Vec<ActiveHold>,
}

impl MailboxState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn active_holds(&self) -> &[ActiveHold] {
        &self.active_holds
    }

    pub fn has_active_holds(&self) -> bool {
        !self.active_holds.is_empty()
    }

    /// Earliest hold expiration deadline in monotonic milliseconds, if any.
    pub fn earliest_hold_deadline_ms(&self) -> Option<u64> {
        self.active_holds.iter().map(|h| h.deadline_ms).min()
    }

    /// Register or refresh a hold lease (`deadline_sec` clamped to at least 1s, matching RFC §6.2).
    pub fn register_hold(
        &mut self,
        id: String,
        deadline_sec: u64,
        label: Option<String>,
        now_ms: u64,
    ) {
        let deadline_ms = now_ms.saturating_add(deadline_sec.max(1).saturating_mul(1000));
        if let Some(existing) = self.active_holds.iter_mut().find(|h| h.id == id) {
            existing.deadline_ms = deadline_ms;
            existing.label = label;
        } else {
            self.active_holds.push(ActiveHold {
                id,
                deadline_ms,
                label,
            });
        }
    }

    /// Explicitly release a hold lease by ID.
    pub fn release_hold(&mut self, id: &str, reason: HoldReleaseReason) -> Option<HoldRelease> {
        let pos = self.active_holds.iter().position(|h| h.id == id)?;
        let hold = self.active_holds.remove(pos);
        Some(HoldRelease {
            id: hold.id,
            label: hold.label,
            reason,
        })
    }

    /// Remove and return all hold leases whose deadline has been reached at `now_ms`.
    pub fn expire_holds(&mut self, now_ms: u64) -> Vec<ActiveHold> {
        let mut expired = Vec::new();
        let mut kept = Vec::with_capacity(self.active_holds.len());
        for hold in self.active_holds.drain(..) {
            if now_ms >= hold.deadline_ms {
                expired.push(hold);
            } else {
                kept.push(hold);
            }
        }
        self.active_holds = kept;
        expired
    }

    /// Enqueue an inbound [`MaildirEnvelope`], performing crash-dedup against `committed_ids`
    /// and releasing any matching `Anix-In-Reply-To` hold lease immediately.
    pub fn enqueue(
        &mut self,
        envelope: MaildirEnvelope,
        committed_ids: &BTreeSet<String>,
    ) -> EnqueueOutcome {
        let msg_id = envelope.headers.message_id.clone().unwrap_or_default();
        if !msg_id.is_empty()
            && (committed_ids.contains(&msg_id) || self.pending_ids.contains(&msg_id))
        {
            return EnqueueOutcome {
                accepted: false,
                duplicate: true,
                released_hold: None,
                compact_requested: false,
            };
        }

        let released_hold = envelope
            .headers
            .in_reply_to
            .as_deref()
            .and_then(|reply_id| self.release_hold(reply_id, HoldReleaseReason::InReplyTo));

        let compact_requested = envelope
            .headers
            .control
            .as_deref()
            .is_some_and(|op| op.eq_ignore_ascii_case("compact"));

        if !msg_id.is_empty() {
            self.pending_ids.insert(msg_id);
        }
        self.pending.push(envelope);

        EnqueueOutcome {
            accepted: true,
            duplicate: false,
            released_hold,
            compact_requested,
        }
    }

    /// Drain all currently queued envelopes into one coalesced user turn batch.
    pub fn drain_batch(&mut self) -> Option<DrainedBatch> {
        if self.pending.is_empty() {
            return None;
        }
        let queued = core::mem::take(&mut self.pending);
        self.pending_ids.clear();

        let count = queued.len();
        let mut message_ids = Vec::with_capacity(count);
        let mut body_sections = Vec::new();
        let mut media = Vec::new();
        let mut reply_targets = Vec::new();
        let mut compact_requested = false;

        for env in queued {
            let mid = env.headers.message_id.clone().unwrap_or_default();
            if !mid.is_empty() {
                message_ids.push(mid.clone());
            }
            if let Some(ref reply_to) = env.headers.reply_to {
                reply_targets.push((reply_to.clone(), mid));
            }
            if env
                .headers
                .control
                .as_deref()
                .is_some_and(|op| op.eq_ignore_ascii_case("compact"))
            {
                compact_requested = true;
            }
            if !env.headers.media.is_empty() {
                media.extend(env.headers.media.iter().cloned());
            }
            if !env.body.is_empty() {
                body_sections.push(format_envelope_body(&env));
            }
        }

        Some(DrainedBatch {
            combined_body: body_sections.join("\n\n"),
            media,
            message_ids,
            reply_targets,
            compact_requested,
            count,
        })
    }
}

/// Format an inbound [`MaildirEnvelope`] into canonical user-turn text (matching RFC §4.3).
pub fn format_envelope_body(env: &MaildirEnvelope) -> String {
    let mut meta = Vec::new();
    if let Some(ref from) = env.headers.from {
        meta.push(format!("from={from}"));
    }
    if let Some(ref in_reply_to) = env.headers.in_reply_to {
        meta.push(format!("in_reply_to={in_reply_to}"));
    }
    if let Some(code) = env.headers.exit_code {
        meta.push(format!("exit_code={code}"));
    }
    if meta.is_empty() {
        env.body.clone()
    } else {
        format!("[{}] {}", meta.join(" "), env.body)
    }
}

/// Format one or more expired hold leases into the normative `hold-expired` system/user notice.
pub fn format_expired_holds_notice(expired: &[ActiveHold]) -> String {
    let mut lines = Vec::with_capacity(expired.len());
    for h in expired {
        if let Some(ref lbl) = h.label {
            lines.push(format!(
                "[hold-expired id={} label=\"{}\"] The lease deadline elapsed without a correlated reply.",
                h.id, lbl
            ));
        } else {
            lines.push(format!(
                "[hold-expired id={}] The lease deadline elapsed without a correlated reply.",
                h.id
            ));
        }
    }
    lines.join("\n")
}
