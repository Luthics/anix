//! `#![no_std]` wire codecs shared across transports (JSONL, Envelope, and Serial/UART).

use alloc::{format, string::String};

use anix_proto::maildir::MaildirEnvelope;
use anix_proto::provider::{ProviderEvent, ProviderRequestRef};
use anix_proto::wal::WalEvent;

/// Canonical JSONL framing helpers.
pub mod jsonl {
    use super::*;

    pub fn encode_request(req: &ProviderRequestRef<'_>) -> Result<String, serde_json::Error> {
        serde_json::to_string(req)
    }

    pub fn decode_provider_event(line: &str) -> Result<ProviderEvent, serde_json::Error> {
        serde_json::from_str(line.trim())
    }

    pub fn encode_wal_event(event: &WalEvent) -> Result<String, serde_json::Error> {
        serde_json::to_string(event)
    }

    pub fn decode_wal_event(line: &str) -> Result<WalEvent, serde_json::Error> {
        serde_json::from_str(line.trim())
    }
}

/// Envelope framing across both RFC Maildir text format and compact JSON wire format.
pub mod envelope {
    use super::*;

    pub fn encode_rfc_text(env: &MaildirEnvelope) -> String {
        env.format()
    }

    pub fn decode_rfc_text(raw: &str, fallback_id: &str) -> MaildirEnvelope {
        MaildirEnvelope::parse(raw, fallback_id)
    }

    pub fn encode_json(env: &MaildirEnvelope) -> Result<String, serde_json::Error> {
        serde_json::to_string(env)
    }

    pub fn decode_json(line: &str) -> Result<MaildirEnvelope, serde_json::Error> {
        serde_json::from_str(line.trim())
    }
}

/// Unified line-framed serial / UART / COM1 wire protocol shared by Linux 0.01, ESP32-C3,
/// and future RTOS / embedded relays.
pub mod serial_wire {
    use super::*;

    pub const PREFIX_START: &str = "ANIX START";
    pub const PREFIX_HELLO: &str = "ANIX HELLO ";
    pub const PREFIX_SESSION: &str = "ANIX SESSION ";
    pub const PREFIX_MSG: &str = "ANIX MSG ";
    pub const PREFIX_WAL: &str = "ANIX WAL ";
    pub const PREFIX_COMPLETE: &str = "ANIX COMPLETE";
    pub const PREFIX_ERROR: &str = "ANIX ERROR ";

    /// Single line-framed message exchanged over a serial / UART / byte-stream transport.
    #[derive(Debug, Clone, PartialEq)]
    pub enum SerialFrame {
        Start,
        Hello(String),
        SessionJson(String),
        Envelope(MaildirEnvelope),
        Wal(WalEvent),
        ProviderEvent(ProviderEvent),
        Complete,
        Error(String),
    }

    /// Encode a [`SerialFrame`] into a single `\n`-free wire line.
    pub fn encode(frame: &SerialFrame) -> Result<String, serde_json::Error> {
        Ok(match frame {
            SerialFrame::Start => PREFIX_START.into(),
            SerialFrame::Hello(peer) => format!("{PREFIX_HELLO}{peer}"),
            SerialFrame::SessionJson(json) => format!("{PREFIX_SESSION}{json}"),
            SerialFrame::Envelope(env) => format!("{PREFIX_MSG}{}", serde_json::to_string(env)?),
            SerialFrame::Wal(ev) => format!("{PREFIX_WAL}{}", serde_json::to_string(ev)?),
            SerialFrame::ProviderEvent(ev) => serde_json::to_string(ev)?,
            SerialFrame::Complete => PREFIX_COMPLETE.into(),
            SerialFrame::Error(msg) => format!("{PREFIX_ERROR}{msg}"),
        })
    }

    /// Decode a single trimmed line from a serial / UART link into a [`SerialFrame`].
    pub fn decode(raw_line: &str) -> Result<SerialFrame, serde_json::Error> {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if line == PREFIX_START {
            return Ok(SerialFrame::Start);
        }
        if let Some(peer) = line.strip_prefix(PREFIX_HELLO) {
            return Ok(SerialFrame::Hello(peer.into()));
        }
        if let Some(json) = line.strip_prefix(PREFIX_SESSION) {
            return Ok(SerialFrame::SessionJson(json.into()));
        }
        if let Some(json) = line.strip_prefix(PREFIX_MSG) {
            return Ok(SerialFrame::Envelope(serde_json::from_str(json)?));
        }
        if let Some(json) = line.strip_prefix(PREFIX_WAL) {
            return Ok(SerialFrame::Wal(serde_json::from_str(json)?));
        }
        if line == PREFIX_COMPLETE {
            return Ok(SerialFrame::Complete);
        }
        if let Some(msg) = line.strip_prefix(PREFIX_ERROR) {
            return Ok(SerialFrame::Error(msg.into()));
        }
        Ok(SerialFrame::ProviderEvent(serde_json::from_str(line)?))
    }
}
