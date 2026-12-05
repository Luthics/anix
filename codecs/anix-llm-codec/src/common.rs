//! Shared Sans-I/O helpers: media resolution, HTTP header rules, cost extraction,
//! and upstream HTTP error classification.

use alloc::{
    borrow::ToOwned,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    vec::Vec,
};

use anix_proto::ir::{ALLOWED_MEDIA_MIMES, IrMessage, MediaAttachment};
use anix_proto::provider::{ERROR_CODE_UNSUPPORTED_MEDIA, ProviderEvent};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use serde_json::{Value, json};
use thiserror::Error;

/// Default HTTP header name used to propagate session routing affinity (v1.1.1 §9.2).
pub const DEFAULT_SESSION_HEADER: &str = "x-session-id";

/// Header required by Anthropic when a browser calls `api.anthropic.com` directly over CORS.
pub const ANTHROPIC_BROWSER_DIRECT_HEADER: &str = "anthropic-dangerous-direct-browser-access";

/// Errors returned by pure Sans-I/O request/response codec operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CodecError {
    #[error("model is missing in both request and encode options")]
    MissingModel,
    #[error("media attachment `{path}` was not resolved before encoding")]
    MediaNotFound { path: String },
    #[error("unsupported media MIME type `{0}`")]
    UnsupportedMime(String),
    #[error("invalid JSON payload: {0}")]
    InvalidJson(String),
}

/// Resolved binary or pre-encoded Base64 payload for a [`MediaAttachment`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaData {
    Bytes(Vec<u8>),
    Base64(String),
}

impl MediaData {
    pub fn to_base64(&self) -> String {
        match self {
            Self::Bytes(bytes) => BASE64_STD.encode(bytes),
            Self::Base64(b64) => b64.clone(),
        }
    }
}

/// Pre-loaded media attachment map keyed by `MediaAttachment::path`.
///
/// Hosts perform any filesystem/blob I/O ahead of time (discovering paths via
/// [`required_media`]), then pass the resolved payloads into `encode_request`.
/// Inline `data:<mime>;base64,<payload>` URIs in `media.path` are also accepted directly.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedMedia {
    entries: BTreeMap<String, MediaData>,
}

impl ResolvedMedia {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_bytes(&mut self, path: impl Into<String>, bytes: Vec<u8>) {
        self.entries.insert(path.into(), MediaData::Bytes(bytes));
    }

    pub fn insert_base64(&mut self, path: impl Into<String>, b64: impl Into<String>) {
        self.entries
            .insert(path.into(), MediaData::Base64(b64.into()));
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Validate MIME type and return standard Base64 content for `media`.
    pub fn resolve_base64(&self, media: &MediaAttachment) -> Result<String, CodecError> {
        if !ALLOWED_MEDIA_MIMES.contains(&media.mime.as_str()) {
            return Err(CodecError::UnsupportedMime(media.mime.clone()));
        }
        if let Some(data) = self.entries.get(&media.path) {
            return Ok(data.to_base64());
        }
        if let Some(inline) = extract_inline_data_uri_base64(&media.path) {
            return Ok(inline.to_owned());
        }
        Err(CodecError::MediaNotFound {
            path: media.path.clone(),
        })
    }
}

fn extract_inline_data_uri_base64(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    meta.ends_with(";base64").then_some(payload)
}

/// Enumerate every [`MediaAttachment`] referenced by `messages` in stream order.
///
/// Callers use this first step to validate/load binary payloads outside the `#![no_std]` codec
/// before calling `encode_request`.
pub fn required_media(messages: &[IrMessage]) -> impl Iterator<Item = &MediaAttachment> {
    messages.iter().flat_map(|msg| match msg {
        IrMessage::User { media, .. } | IrMessage::Tool { media, .. } => media.as_slice(),
        IrMessage::System { .. } | IrMessage::Assistant { .. } => &[],
    })
}

/// Returns `true` if any message in `messages` carries a media attachment.
pub fn messages_have_media(messages: &[IrMessage]) -> bool {
    required_media(messages).next().is_some()
}

/// Resolve the optional `(header_name, session_id)` pair from `params.session_header` and
/// the effective `session_id` (v1.1.1 §9.2), recording any validation warning into `warnings`.
pub fn resolve_session_header(
    params: &BTreeMap<String, Value>,
    session_id: Option<&str>,
    warnings: &mut Vec<String>,
) -> Option<(String, String)> {
    let sid = session_id.map(str::trim).filter(|s| !s.is_empty())?;
    match params.get("session_header") {
        None | Some(Value::Bool(true)) => Some((DEFAULT_SESSION_HEADER.to_owned(), sid.to_owned())),
        Some(Value::Bool(false)) | Some(Value::Null) => None,
        Some(Value::String(name)) => {
            let trimmed = name.trim();
            if is_valid_http_header_name(trimmed) {
                Some((trimmed.to_owned(), sid.to_owned()))
            } else {
                warnings.push(format!("ignoring invalid `session_header` name `{name}`"));
                None
            }
        }
        Some(_) => {
            warnings.push("ignoring invalid `session_header` param".to_owned());
            None
        }
    }
}

fn is_valid_http_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Parse tool call JSON arguments, tolerating empty strings and invalid JSON safely.
pub fn parse_tool_arguments(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    serde_json::from_str(trimmed).unwrap_or_else(|_| json!({ "raw": trimmed }))
}

/// Detect upstream HTTP rejection of image/media inputs so `anix` fails fast without retry (v1.1 §5.5).
pub fn is_unsupported_media_error(status: u16, err_body: &str, request_has_media: bool) -> bool {
    if !request_has_media {
        return false;
    }
    if status == 415 {
        return true;
    }
    if !matches!(status, 400 | 422) {
        return false;
    }
    let lower = err_body.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "does not support image",
        "does not support vision",
        "not support image",
        "not support vision",
        "image is not supported",
        "images are not supported",
        "unsupported media",
        "unsupported_media",
        "image_url",
        "input_image",
        "invalid_image",
        "image input",
        "multimodal",
        "vision",
        "cannot process image",
        "cannot read image",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

/// Classify a non-2xx upstream HTTP status and error body into a canonical [`ProviderEvent::Error`].
pub fn classify_http_error(status: u16, err_body: &str, request_has_media: bool) -> ProviderEvent {
    let (code, retryable) = if status == 429 {
        ("rate_limit", true)
    } else if status == 408 || status == 529 || status >= 500 {
        ("server_error", true)
    } else if status == 401 || status == 403 {
        ("auth_error", false)
    } else if status == 402 {
        ("payment_required", false)
    } else if status == 404 {
        ("not_found", false)
    } else if is_unsupported_media_error(status, err_body, request_has_media) {
        (ERROR_CODE_UNSUPPORTED_MEDIA, false)
    } else {
        ("client_error", false)
    };
    let snippet: String = err_body.chars().take(512).collect();
    let message = format!("HTTP {status}: {snippet}");
    ProviderEvent::Error {
        code: code.to_owned(),
        message,
        retryable,
    }
}

/// Extract optional provider-reported USD cost from a raw upstream `usage` object.
///
/// Supports OpenRouter (`usage.cost`, plus BYOK `usage.cost_details.upstream_inference_cost`)
/// and generic `usage.total_cost`. Returns `None` if absent or invalid; never computes cost.
pub fn parse_optional_cost(usage: &Value) -> Option<f64> {
    let valid = |v: &Value| v.as_f64().filter(|n| n.is_finite() && *n >= 0.0);
    let direct = usage.get("cost").and_then(valid);
    let upstream = usage
        .get("cost_details")
        .and_then(|d| d.get("upstream_inference_cost"))
        .and_then(valid);
    match (direct, upstream) {
        (Some(c), _) if c > 0.0 => Some(c),
        (Some(0.0), Some(u)) if u > 0.0 => Some(u),
        (Some(c), _) => Some(c),
        (None, Some(u)) => Some(u),
        (None, None) => usage.get("total_cost").and_then(valid),
    }
}

/// Strip URL query parameters and redact any API key occurrence before reporting errors.
pub fn sanitize_error_text(raw: &str, api_key: &str) -> String {
    let mut out = raw.to_string();
    if !api_key.trim().is_empty() {
        out = out.replace(api_key.trim(), "[REDACTED]");
    }
    if let Some(q) = out.find("?key=") {
        let end = out[q..]
            .find(char::is_whitespace)
            .map(|off| q + off)
            .unwrap_or(out.len());
        out.replace_range(q..end, "?key=[REDACTED]");
    }
    out
}

/// Extract the ASCII lowercase value of a response header by case-insensitive name.
pub fn find_header_ci<'a>(headers: &'a [(&str, &str)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| *v)
}
