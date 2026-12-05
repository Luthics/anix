//! Maildir message envelope framing for `--inbox`, `anix send [--wait]`, and `--notify` (Section 4.3).
//!
//! Plain text files placed directly into `<MAILDIR>/new/` are accepted with zero framing;
//! structured messages prepend `Anix-*:` header lines terminated by a blank line (`\n\n`).

use alloc::{borrow::ToOwned, collections::BTreeMap, format, string::String, vec::Vec};

use serde::{Deserialize, Serialize};

use crate::ir::MediaAttachment;

/// Maximum number of `Anix-X-*` extension headers accepted per envelope (`no_std` safety bound).
pub const MAX_EXTRA_HEADERS: usize = 32;
/// Maximum byte length of a normalized `Anix-X-*` header key suffix (without `Anix-X-`).
pub const MAX_EXTRA_HEADER_KEY_BYTES: usize = 64;
/// Maximum byte length of an `Anix-X-*` header value (`no_std` safety bound).
pub const MAX_EXTRA_HEADER_VAL_BYTES: usize = 1024;

/// Normalize and validate an `Anix-X-*` extension header key into its canonical ASCII-lowercase
/// suffix (without the `Anix-X-` prefix).
///
/// Accepts either bare suffixes (`"To"`, `"hop-limit"`) or full header names (`"Anix-X-To"`).
/// Suffixes must be `1..=64` ASCII bytes containing only `[A-Za-z0-9_-]`, starting and ending
/// with an ASCII alphanumeric byte.
pub fn normalize_x_header_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let suffix = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("anix-x-") {
        &trimmed[7..]
    } else {
        trimmed
    };
    let bytes = suffix.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_EXTRA_HEADER_KEY_BYTES {
        return None;
    }
    if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return None;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
    {
        return None;
    }
    Some(suffix.to_ascii_lowercase())
}

/// Format a normalized or raw extension key into canonical wire header form (`Anix-X-Hop-Limit`).
pub fn format_x_header_name(raw_key: &str) -> Option<String> {
    let norm = normalize_x_header_key(raw_key)?;
    let mut out = String::with_capacity(7 + norm.len());
    out.push_str("Anix-X-");
    let mut cap_next = true;
    for ch in norm.chars() {
        if ch == '-' {
            out.push('-');
            cap_next = true;
        } else if cap_next {
            out.push(ch.to_ascii_uppercase());
            cap_next = false;
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

/// Optional structured headers at the top of a Maildir message file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaildirHeaders {
    /// Globally unique message ID used for WAL crash deduplication (`Anix-Message-Id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// Temporary reply Maildir path for synchronous `anix send --wait` (`Anix-Reply-To`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// Correlated lease or message ID; releases matching `hold` leases (`Anix-In-Reply-To`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    /// Optional sender label (`Anix-From`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Kernel control operation such as `"compact"` (`Anix-Control`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<String>,
    /// Process exit code carried on `--wait` replies and `--notify` callbacks (`Anix-Exit-Code`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Optional local media attachments carried via repeatable `Anix-Media: <mime> <path>` headers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<MediaAttachment>,
    /// Optional Layer 4+ routing/transport extension headers (`Anix-X-<Key>: <Value>`).
    ///
    /// Keys are stored as canonical ASCII-lowercase suffixes without the `Anix-X-` prefix
    /// (e.g., `Anix-X-To: cap://coder` -> key `"to"`, value `"cap://coder"`).
    /// Unknown non-`Anix-X-*` headers remain ignored by the kernel.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, String>,
}

impl MaildirHeaders {
    pub fn is_empty(&self) -> bool {
        self.message_id.is_none()
            && self.reply_to.is_none()
            && self.in_reply_to.is_none()
            && self.from.is_none()
            && self.control.is_none()
            && self.exit_code.is_none()
            && self.media.is_empty()
            && self.extra.is_empty()
    }
}

/// Parsed Maildir message (optional `Anix-*:` headers + UTF-8 body).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaildirEnvelope {
    #[serde(default)]
    pub headers: MaildirHeaders,
    #[serde(default)]
    pub body: String,
}

impl MaildirEnvelope {
    /// Format into a Maildir file payload. Emits raw body when all headers are empty.
    pub fn format(&self) -> String {
        if self.headers.is_empty() {
            return self.body.clone();
        }
        let mut out = String::new();
        if let Some(ref v) = self.headers.message_id {
            out.push_str("Anix-Message-Id: ");
            out.push_str(&sanitize_header_val(v));
            out.push('\n');
        }
        if let Some(ref v) = self.headers.reply_to {
            out.push_str("Anix-Reply-To: ");
            out.push_str(&sanitize_header_val(v));
            out.push('\n');
        }
        if let Some(ref v) = self.headers.in_reply_to {
            out.push_str("Anix-In-Reply-To: ");
            out.push_str(&sanitize_header_val(v));
            out.push('\n');
        }
        if let Some(ref v) = self.headers.from {
            out.push_str("Anix-From: ");
            out.push_str(&sanitize_header_val(v));
            out.push('\n');
        }
        if let Some(ref v) = self.headers.control {
            out.push_str("Anix-Control: ");
            out.push_str(&sanitize_header_val(v));
            out.push('\n');
        }
        if let Some(code) = self.headers.exit_code {
            out.push_str(&format!("Anix-Exit-Code: {code}\n"));
        }
        for m in &self.headers.media {
            out.push_str("Anix-Media: ");
            out.push_str(&sanitize_header_val(&m.mime));
            out.push(' ');
            out.push_str(&sanitize_header_val(&m.path));
            out.push('\n');
        }
        for (k, v) in &self.headers.extra {
            if let Some(name) = format_x_header_name(k) {
                let clean = sanitize_header_val(v);
                if !clean.is_empty() && clean.len() <= MAX_EXTRA_HEADER_VAL_BYTES {
                    out.push_str(&name);
                    out.push_str(": ");
                    out.push_str(&clean);
                    out.push('\n');
                }
            }
        }
        out.push('\n');
        out.push_str(&self.body);
        out
    }

    /// Parse raw Maildir file contents; falls back cleanly to plain text when no `Anix-*:` header
    /// prefix is present. `fallback_id` (typically the Maildir filename) populates `message_id`
    /// whenever `Anix-Message-Id` is omitted.
    pub fn parse(raw: &str, fallback_id: &str) -> Self {
        if !starts_with_anix_header(raw) {
            return Self {
                headers: MaildirHeaders {
                    message_id: Some(fallback_id.to_owned()),
                    ..Default::default()
                },
                body: raw.to_owned(),
            };
        }

        let mut headers = MaildirHeaders::default();
        let mut cursor = 0usize;
        let bytes = raw.as_bytes();
        let mut body_start = raw.len();

        while cursor < bytes.len() {
            let line_end = bytes[cursor..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|rel| cursor + rel)
                .unwrap_or(bytes.len());
            let mut line = &raw[cursor..line_end];
            if let Some(stripped) = line.strip_suffix('\r') {
                line = stripped;
            }
            let next_cursor = if line_end < bytes.len() {
                line_end + 1
            } else {
                bytes.len()
            };

            if line.is_empty() {
                body_start = next_cursor;
                break;
            }

            if let Some((key, val)) = line.split_once(':') {
                let val = val.trim();
                match key.trim().to_ascii_lowercase().as_str() {
                    "anix-message-id" if !val.is_empty() => {
                        headers.message_id = Some(val.to_owned());
                    }
                    "anix-reply-to" if !val.is_empty() => {
                        headers.reply_to = Some(val.to_owned());
                    }
                    "anix-in-reply-to" if !val.is_empty() => {
                        headers.in_reply_to = Some(val.to_owned());
                    }
                    "anix-from" if !val.is_empty() => {
                        headers.from = Some(val.to_owned());
                    }
                    "anix-control" if !val.is_empty() => {
                        headers.control = Some(val.to_owned());
                    }
                    "anix-exit-code" => {
                        if let Ok(code) = val.parse::<i32>() {
                            headers.exit_code = Some(code);
                        }
                    }
                    "anix-media" => {
                        if let Some((mime, path)) = val.split_once(char::is_whitespace) {
                            let mime = mime.trim();
                            let path = path.trim();
                            if !mime.is_empty() && !path.is_empty() {
                                headers.media.push(MediaAttachment {
                                    mime: mime.to_owned(),
                                    path: path.to_owned(),
                                });
                            }
                        }
                    }
                    k if k.starts_with("anix-x-")
                        && !val.is_empty()
                        && val.len() <= MAX_EXTRA_HEADER_VAL_BYTES =>
                    {
                        if let Some(suffix) = normalize_x_header_key(k)
                            && (headers.extra.contains_key(&suffix)
                                || headers.extra.len() < MAX_EXTRA_HEADERS)
                        {
                            headers.extra.insert(suffix, val.to_owned());
                        }
                    }
                    _ => {}
                }
            }
            cursor = next_cursor;
        }

        if headers.message_id.is_none() {
            headers.message_id = Some(fallback_id.to_owned());
        }

        Self {
            headers,
            body: raw[body_start..].to_owned(),
        }
    }

    /// Return the resolved non-empty message ID.
    pub fn message_id(&self) -> &str {
        self.headers.message_id.as_deref().unwrap_or("")
    }
}

fn starts_with_anix_header(raw: &str) -> bool {
    let first_line = raw.lines().next().unwrap_or("").trim_end_matches('\r');
    let Some((key, _)) = first_line.split_once(':') else {
        return false;
    };
    let lower = key.trim().to_ascii_lowercase();
    lower.starts_with("anix-") && !lower.contains(char::is_whitespace)
}

fn sanitize_header_val(v: &str) -> String {
    v.replace(['\r', '\n'], " ").trim().to_owned()
}
