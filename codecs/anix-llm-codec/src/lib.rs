//! Pure `#![no_std]` + `alloc` Sans-I/O HTTP/SSE wire codec for upstream LLM protocols.
//!
//! Decouples Canonical IR v1 ↔ OpenAI Responses / OpenAI Compat / Anthropic Messages
//! translation from HTTP clients, filesystem access, and OS timers so the exact same wire
//! codec runs across:
//! - Native CLI (`host/anix-providers`, backed by `ureq`)
//! - Browser WebAssembly (`bindings/wasm`, backed by `fetch()` + `ReadableStream`)
//! - C ABI (`bindings/c`, backed by Bun/Node/Python/Go/C/Win95 hosts)
//! - Bare-metal / embedded ports (`ports/esp32c3`, `ports/linux-i386`)
//!
//! This crate intentionally belongs to Layer 2 (`codecs/`), never `core/`, and has zero
//! knowledge of OAuth flows, token refresh, or OS I/O.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub mod anthropic;
pub mod common;
pub mod models;
pub mod openai_compat;
pub mod openai_responses;
pub mod sse;

use alloc::{borrow::ToOwned, format, string::String, vec::Vec};

use anix_proto::ir::{IrMessage, IrStream};
use anix_proto::provider::{ProviderEvent, ProviderRequestRef, RequestHeaderRef};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use common::{
    ANTHROPIC_BROWSER_DIRECT_HEADER, CodecError, DEFAULT_SESSION_HEADER, MediaData, ResolvedMedia,
    classify_http_error, find_header_ci, is_unsupported_media_error, messages_have_media,
    parse_optional_cost, parse_tool_arguments, required_media, resolve_session_header,
    sanitize_error_text,
};
pub use models::{
    ListedModel, ModelPricing, decode_models_response, encode_models_request, models_endpoint_url,
    parse_models_response,
};
pub use sse::{SseFrame, SseFramer};

/// Built-in upstream HTTP/SSE wire protocol dialects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Dialect {
    OpenAiResponses,
    OpenAiCompat,
    Anthropic,
}

impl Dialect {
    /// All built-in dialects in canonical order.
    pub const ALL: &'static [Self] = &[Self::OpenAiResponses, Self::OpenAiCompat, Self::Anthropic];

    /// Short canonical dialect identifier (matches `[providers.<name>]`).
    pub const fn name(self) -> &'static str {
        match self {
            Self::OpenAiResponses => "openai-responses",
            Self::OpenAiCompat => "openai-compat",
            Self::Anthropic => "anthropic",
        }
    }

    /// BusyBox symlink binary name (`anix-provider-<dialect>`).
    pub const fn bin_name(self) -> &'static str {
        match self {
            Self::OpenAiResponses => "anix-provider-openai-responses",
            Self::OpenAiCompat => "anix-provider-openai-compat",
            Self::Anthropic => "anix-provider-anthropic",
        }
    }

    /// Default upstream API base URL when no custom `base_url` is supplied.
    pub const fn default_base_url(self) -> &'static str {
        match self {
            Self::OpenAiResponses | Self::OpenAiCompat => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com",
        }
    }

    /// Parse a dialect name or BusyBox symlink basename (`anix-provider-<dialect>`).
    pub fn from_name(raw: &str) -> Option<Self> {
        let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
        let without_exe = base.strip_suffix(".exe").unwrap_or(base);
        let stripped = without_exe
            .strip_prefix("anix-provider-")
            .unwrap_or(without_exe);
        match stripped {
            "openai-responses" => Some(Self::OpenAiResponses),
            "openai-compat" => Some(Self::OpenAiCompat),
            "anthropic" => Some(Self::Anthropic),
            _ => None,
        }
    }

    /// Resolve the upstream inference endpoint URL from `base_url`.
    pub fn endpoint_url(self, base_url: &str) -> String {
        match self {
            Self::OpenAiResponses => openai_responses::endpoint_url(base_url),
            Self::OpenAiCompat => openai_compat::endpoint_url(base_url),
            Self::Anthropic => anthropic::endpoint_url(base_url),
        }
    }

    /// Resolve the upstream `/models` discovery endpoint URL from `base_url`.
    pub fn models_endpoint_url(self, base_url: &str) -> String {
        models_endpoint_url(self, base_url)
    }
}

/// Static HTTP authentication scheme (codec intentionally never handles OAuth flows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Auth<'a> {
    #[default]
    None,
    Bearer(&'a str),
    XApiKey(&'a str),
}

impl<'a> Auth<'a> {
    /// Derive the standard authentication header for `dialect` from a raw API key.
    /// Empty or whitespace-only keys map to [`Auth::None`] (for local/intranet endpoints).
    pub fn for_dialect(dialect: Dialect, api_key: &'a str) -> Self {
        let trimmed = api_key.trim();
        if trimmed.is_empty() {
            return Self::None;
        }
        match dialect {
            Dialect::Anthropic => Self::XApiKey(trimmed),
            Dialect::OpenAiResponses | Dialect::OpenAiCompat => Self::Bearer(trimmed),
        }
    }

    /// Convert into an HTTP `(header_name, header_value)` pair if authenticated.
    pub fn into_header(self) -> Option<(String, String)> {
        match self {
            Self::None => None,
            Self::Bearer(key) => {
                let k = key.trim();
                (!k.is_empty()).then(|| ("Authorization".to_owned(), format!("Bearer {k}")))
            }
            Self::XApiKey(key) => {
                let k = key.trim();
                (!k.is_empty()).then(|| ("x-api-key".to_owned(), k.to_owned()))
            }
        }
    }
}

/// Per-request encoding options passed alongside a [`ProviderRequestRef`].
#[derive(Debug, Clone, Default)]
pub struct EncodeOptions<'a> {
    /// Upstream base URL; falls back to [`Dialect::default_base_url`] when absent or empty.
    pub base_url: Option<&'a str>,
    /// Optional raw API key mapped via [`Auth::for_dialect`] unless `auth` is set explicitly.
    pub api_key: Option<&'a str>,
    /// Explicit auth override (takes precedence over `api_key`).
    pub auth: Option<Auth<'a>>,
    /// Model override; falls back to `req.model`.
    pub model: Option<&'a str>,
    /// Session routing affinity ID override; falls back to `req.session_id`.
    pub session_id: Option<&'a str>,
    /// When `true` with [`Dialect::Anthropic`], includes
    /// `anthropic-dangerous-direct-browser-access: true` for direct browser CORS requests.
    pub browser_direct: bool,
    /// Optional extra HTTP headers appended after dialect defaults.
    pub extra_headers: Vec<(String, String)>,
}

/// Pure data representation of an encoded upstream HTTP request ready for any transport
/// (`ureq`, browser `fetch()`, `curl`, `libanix` host, embedded TCP/TLS).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncodedHttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub has_media: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Build only the upstream JSON body (plus non-fatal translation warnings) for a dialect.
pub fn build_request_body(
    dialect: Dialect,
    header: &RequestHeaderRef<'_>,
    messages: &[IrMessage],
    model: &str,
    session_id: Option<&str>,
    media: &ResolvedMedia,
) -> Result<(Value, Vec<String>), CodecError> {
    match dialect {
        Dialect::OpenAiResponses => {
            openai_responses::build_request_body(header, messages, model, session_id, media)
        }
        Dialect::OpenAiCompat => {
            openai_compat::build_request_body(header, messages, model, session_id, media)
        }
        Dialect::Anthropic => anthropic::build_request_body(header, messages, model, media),
    }
}

/// Encode a zero-copy [`ProviderRequestRef`] into an [`EncodedHttpRequest`] (URL, headers, JSON body).
pub fn encode_request(
    dialect: Dialect,
    req: &ProviderRequestRef<'_>,
    opts: &EncodeOptions<'_>,
    media: &ResolvedMedia,
) -> Result<EncodedHttpRequest, CodecError> {
    let model = opts
        .model
        .or(req.model)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(CodecError::MissingModel)?;

    let session_id = opts
        .session_id
        .or(req.session_id)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let base_url = opts
        .base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| dialect.default_base_url());

    let auth = opts.auth.unwrap_or_else(|| {
        opts.api_key
            .map(|k| Auth::for_dialect(dialect, k))
            .unwrap_or(Auth::None)
    });

    let (body_val, mut warnings) =
        build_request_body(dialect, &req.header, req.messages, model, session_id, media)?;

    let headers = match dialect {
        Dialect::OpenAiResponses => openai_responses::build_headers(
            &req.header,
            req.messages,
            auth,
            session_id,
            opts,
            &mut warnings,
        ),
        Dialect::OpenAiCompat => {
            openai_compat::build_headers(&req.header, auth, session_id, opts, &mut warnings)
        }
        Dialect::Anthropic => {
            anthropic::build_headers(&req.header, auth, session_id, opts, &mut warnings)
        }
    };

    let body = serde_json::to_string(&body_val)
        .map_err(|err| CodecError::InvalidJson(format!("{err}")))?;

    Ok(EncodedHttpRequest {
        method: "POST".to_owned(),
        url: dialect.endpoint_url(base_url),
        headers,
        body,
        has_media: messages_have_media(req.messages),
        warnings,
    })
}

/// Convenience wrapper to encode an owned [`IrStream`] without cloning messages.
pub fn encode_ir_stream(
    dialect: Dialect,
    stream: &IrStream,
    opts: &EncodeOptions<'_>,
    media: &ResolvedMedia,
) -> Result<EncodedHttpRequest, CodecError> {
    let view = ProviderRequestRef::new(
        &stream.header,
        &stream.messages,
        None,
        opts.session_id,
        opts.model,
        None,
    );
    encode_request(dialect, &view, opts, media)
}

/// Response body framing detected from HTTP response headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseKind {
    EventStream,
    Json,
}

/// Summary returned by [`StreamDecoder::feed`] and [`StreamDecoder::finish`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeedReport {
    /// Number of complete SSE frames processed during this call.
    pub frames_processed: usize,
    /// `true` once a terminal `Done` or `Error` event has been emitted.
    pub terminated: bool,
    /// `true` if the terminal event was `ProviderEvent::Error`.
    pub had_error: bool,
}

#[derive(Debug)]
enum DialectState {
    OpenAiResponses(openai_responses::ResponsesStreamState),
    OpenAiCompat(openai_compat::CompatStreamState),
    Anthropic(anthropic::AnthropicStreamState),
}

/// Stateful, zero-I/O streaming HTTP response decoder supporting both `text/event-stream`
/// (arbitrary byte chunks) and non-streaming `application/json` fallbacks across all dialects.
#[derive(Debug)]
pub struct StreamDecoder {
    dialect: Dialect,
    framer: SseFramer,
    state: DialectState,
    kind: ResponseKind,
    json_buf: Vec<u8>,
}

impl StreamDecoder {
    /// Create a fresh decoder for `dialect` (defaults to `text/event-stream` until
    /// [`Self::on_response_headers`] inspects the upstream `Content-Type`).
    pub fn new(dialect: Dialect) -> Self {
        let state = match dialect {
            Dialect::OpenAiResponses => {
                DialectState::OpenAiResponses(openai_responses::ResponsesStreamState::default())
            }
            Dialect::OpenAiCompat => {
                DialectState::OpenAiCompat(openai_compat::CompatStreamState::default())
            }
            Dialect::Anthropic => {
                DialectState::Anthropic(anthropic::AnthropicStreamState::default())
            }
        };
        Self {
            dialect,
            framer: SseFramer::new(),
            state,
            kind: ResponseKind::EventStream,
            json_buf: Vec::new(),
        }
    }

    pub const fn dialect(&self) -> Dialect {
        self.dialect
    }

    pub const fn response_kind(&self) -> ResponseKind {
        self.kind
    }

    /// Inspect upstream HTTP response headers (`Content-Type`, `x-codex-turn-state`, etc.).
    ///
    /// Automatically switches into JSON-body mode if `Content-Type` contains `application/json`,
    /// while still allowing callers to feed response bytes through [`Self::feed`] + [`Self::finish`].
    pub fn on_response_headers(&mut self, headers: &[(&str, &str)]) -> ResponseKind {
        if let DialectState::OpenAiResponses(st) = &mut self.state {
            st.ingest_response_headers(headers);
        }
        let is_json = find_header_ci(headers, "content-type")
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"));
        self.kind = if is_json {
            ResponseKind::Json
        } else {
            ResponseKind::EventStream
        };
        self.kind
    }

    /// Explicitly set response mode (e.g., when response headers are unavailable or already parsed).
    pub fn set_response_kind(&mut self, kind: ResponseKind) {
        self.kind = kind;
    }

    /// Feed an arbitrary slice of response body bytes and append decoded [`ProviderEvent`]s to `out`.
    pub fn feed(&mut self, chunk: &[u8], out: &mut Vec<ProviderEvent>) -> FeedReport {
        if self.is_terminated() {
            return self.report(0);
        }
        match self.kind {
            ResponseKind::Json => {
                self.json_buf.extend_from_slice(chunk);
                self.report(0)
            }
            ResponseKind::EventStream => {
                let mut frames = 0usize;
                let state = &mut self.state;
                self.framer.feed(chunk, |frame| {
                    if !state_is_terminated(state) {
                        frames += 1;
                        dispatch_frame(state, &frame.event, &frame.data, out);
                    }
                });
                self.report(frames)
            }
        }
    }

    /// Signal clean EOF on the response body, flushing any buffered SSE/JSON data and
    /// guaranteeing a terminal `Done` or `Error` event.
    pub fn finish(&mut self, out: &mut Vec<ProviderEvent>) -> FeedReport {
        if self.is_terminated() {
            return self.report(0);
        }
        match self.kind {
            ResponseKind::Json => {
                let raw_bytes = core::mem::take(&mut self.json_buf);
                let raw = String::from_utf8_lossy(&raw_bytes);
                match &mut self.state {
                    DialectState::OpenAiResponses(st) => st.decode_json_body(&raw, out),
                    DialectState::OpenAiCompat(st) => st.decode_json_body(&raw, out),
                    DialectState::Anthropic(st) => st.decode_json_body(&raw, out),
                }
                self.report(1)
            }
            ResponseKind::EventStream => {
                let mut frames = 0usize;
                let state = &mut self.state;
                self.framer.finish(|frame| {
                    if !state_is_terminated(state) {
                        frames += 1;
                        dispatch_frame(state, &frame.event, &frame.data, out);
                    }
                });
                match &mut self.state {
                    DialectState::OpenAiResponses(st) => st.finish(out),
                    DialectState::OpenAiCompat(st) => st.finish(out),
                    DialectState::Anthropic(st) => st.finish(out),
                }
                self.report(frames)
            }
        }
    }

    pub fn is_terminated(&self) -> bool {
        state_is_terminated(&self.state)
    }

    pub fn had_error(&self) -> bool {
        match &self.state {
            DialectState::OpenAiResponses(st) => st.had_error(),
            DialectState::OpenAiCompat(st) => st.had_error(),
            DialectState::Anthropic(st) => st.had_error(),
        }
    }

    fn report(&self, frames_processed: usize) -> FeedReport {
        FeedReport {
            frames_processed,
            terminated: self.is_terminated(),
            had_error: self.had_error(),
        }
    }
}

/// One-shot helper to decode a complete non-streaming `application/json` response body.
pub fn decode_json_response(
    dialect: Dialect,
    raw: &str,
    headers: &[(&str, &str)],
    out: &mut Vec<ProviderEvent>,
) -> FeedReport {
    let mut decoder = StreamDecoder::new(dialect);
    decoder.on_response_headers(headers);
    decoder.set_response_kind(ResponseKind::Json);
    decoder.feed(raw.as_bytes(), out);
    decoder.finish(out)
}

fn state_is_terminated(state: &DialectState) -> bool {
    match state {
        DialectState::OpenAiResponses(st) => st.is_terminated(),
        DialectState::OpenAiCompat(st) => st.is_terminated(),
        DialectState::Anthropic(st) => st.is_terminated(),
    }
}

fn dispatch_frame(state: &mut DialectState, event: &str, data: &str, out: &mut Vec<ProviderEvent>) {
    match state {
        DialectState::OpenAiResponses(st) => st.dispatch_sse_frame(event, data, out),
        DialectState::OpenAiCompat(st) => st.dispatch_sse_frame(data, out),
        DialectState::Anthropic(st) => st.dispatch_sse_frame(event, data, out),
    }
}
