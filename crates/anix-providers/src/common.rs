//! Shared HTTP/SSE transport, environment loading, lazy media Base64 encoding,
//! and JSONL event emission used across all built-in Provider dialects (Sections 9.1 & 9.2).

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, Write};
use std::time::{Duration, Instant};

use anix_proto::exit_code::ExitCode;
use anix_proto::ir::{ALLOWED_MEDIA_MIMES, MediaAttachment};
use anix_proto::provider::{ERROR_CODE_UNSUPPORTED_MEDIA, ProviderEvent, ProviderMode};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use crate::Dialect;

/// Errors raised while translating Canonical IR v1 into an upstream provider payload.
#[derive(Debug, Error)]
pub enum TranslateError {
    #[error("media file not found or unreadable at `{path}`: {source}")]
    MediaNotFound {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("unsupported media MIME type `{0}`")]
    UnsupportedMime(String),
}

/// Provider runtime parameters read from injected environment variables (Section 9.2).
#[derive(Debug, Clone)]
pub struct ProviderEnv {
    pub base_url: String,
    pub api_key: String,
    pub timeout_sec: u64,
    pub model: String,
    pub session_id: Option<String>,
}

impl ProviderEnv {
    pub fn from_env(dialect: Dialect) -> Result<Self, (ExitCode, &'static str, String)> {
        Self::from_env_for_mode(dialect, ProviderMode::Oneshot)
    }

    pub fn from_env_for_mode(
        dialect: Dialect,
        mode: ProviderMode,
    ) -> Result<Self, (ExitCode, &'static str, String)> {
        let base_url = std::env::var("ANIX_PROVIDER_BASE_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| dialect.default_base_url().to_owned());
        // Empty API key is permitted for local/intranet unauthenticated endpoints (Section 10.3).
        let api_key = std::env::var("ANIX_PROVIDER_API_KEY").unwrap_or_default();
        let model = std::env::var("ANIX_MODEL").unwrap_or_default();
        if mode == ProviderMode::Oneshot && model.trim().is_empty() {
            return Err((
                ExitCode::UsageError,
                "model_missing",
                "ANIX_MODEL is empty or unset".into(),
            ));
        }
        let timeout_sec = std::env::var("ANIX_PROVIDER_TIMEOUT_SEC")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(120);
        let session_id = std::env::var("ANIX_SESSION_ID")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key,
            timeout_sec,
            model,
            session_id,
        })
    }

    /// Derive per-request effective env (allowing coprocess requests to override model/timeout/session_id).
    pub fn with_overrides(
        &self,
        model: Option<&str>,
        timeout_sec: Option<u64>,
        session_id: Option<&str>,
    ) -> Self {
        Self {
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            timeout_sec: timeout_sec.filter(|&v| v > 0).unwrap_or(self.timeout_sec),
            model: model
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| self.model.clone()),
            session_id: session_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| self.session_id.clone()),
        }
    }
}

/// Default HTTP header name used to propagate session routing affinity (v1.1.1 §9.2).
pub const DEFAULT_SESSION_HEADER: &str = "x-session-id";

/// Resolve the optional `(header_name, session_id)` pair from `params.session_header` and
/// the effective `session_id` (v1.1.1 §9.2).
///
/// - Absent or `true` -> `("x-session-id", sid)`
/// - `false` or `null` -> disabled (`None`)
/// - Non-empty valid HTTP token string -> `(custom_name, sid)`
pub fn resolve_session_header(
    params: &BTreeMap<String, Value>,
    session_id: Option<&str>,
    tag: &str,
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
                eprintln!("{tag}: warning: ignoring invalid `session_header` name `{name}`");
                None
            }
        }
        Some(_) => {
            eprintln!("{tag}: warning: ignoring invalid `session_header` param");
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

/// Default heartbeat interval emitted by [`drive_sse_reader`] while streaming silent SSE frames.
pub const DEFAULT_SSE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);

/// Compute a throttled heartbeat interval proportional to `timeout_sec` (clamped to `[250ms, 5s]`)
/// so long tool-call argument streams refresh `anix-core`'s sliding idle deadline without noise.
pub fn heartbeat_interval_for_timeout(timeout_sec: u64) -> Duration {
    let ms = timeout_sec.max(1).saturating_mul(1000) / 3;
    Duration::from_millis(ms.clamp(250, 5_000))
}

fn streaming_phase_timeouts(timeout_sec: u64) -> (Duration, Duration) {
    let idle = Duration::from_secs(timeout_sec.max(1));
    let connect = Duration::from_secs(timeout_sec.clamp(1, 30));
    (connect, idle)
}

/// Construct a reusable `ureq::Agent` for HTTP keep-alive & TLS session pooling across turns.
///
/// Uses phase + per-I/O idle timeouts (no `timeout_global`) so long-running streaming reasoning
/// or tool-call turns continue as long as bytes arrive within `default_timeout_sec`, while
/// stalled connections still fail deterministically.
pub fn build_http_agent(default_timeout_sec: u64) -> ureq::Agent {
    let (connect, idle) = streaming_phase_timeouts(default_timeout_sec);
    let config = ureq::Agent::config_builder()
        .timeout_global(None)
        .timeout_resolve(Some(connect))
        .timeout_connect(Some(connect))
        .timeout_send_request(Some(idle))
        .timeout_send_body(Some(idle))
        .timeout_recv_response(Some(idle))
        .timeout_per_read(Some(idle))
        .timeout_per_write(Some(idle))
        .http_status_as_error(false)
        .build();
    config.into()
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

/// Emit a single JSONL [`ProviderEvent`] to `stdout` and flush immediately.
pub fn emit_event(event: &ProviderEvent) {
    if let Ok(line) = serde_json::to_string(event) {
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

/// Lazily validate MIME type and read a local media file from disk into standard Base64 (Section 9.1).
pub fn read_media_base64(media: &MediaAttachment) -> Result<String, TranslateError> {
    if !ALLOWED_MEDIA_MIMES.contains(&media.mime.as_str()) {
        return Err(TranslateError::UnsupportedMime(media.mime.clone()));
    }
    let bytes = fs::read(&media.path).map_err(|source| TranslateError::MediaNotFound {
        path: media.path.clone(),
        source,
    })?;
    Ok(BASE64_STD.encode(bytes))
}

/// Parse tool call JSON arguments, tolerating empty strings and invalid JSON safely.
pub fn parse_tool_arguments(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    serde_json::from_str(trimmed).unwrap_or_else(|_| json!({ "raw": trimmed }))
}

/// Send ONE single-shot HTTP POST request (zero implicit retries; Section 9.2).
///
/// On non-2xx HTTP status or transport/serialization error, emits the corresponding
/// `ProviderEvent::Error`, prints to `stderr`, and returns the mapped `ExitCode`.
pub fn send_single_shot_post<F>(
    tag: &str,
    url: &str,
    timeout_sec: u64,
    extra_headers: &[(String, String)],
    body: &Value,
    sink: &mut F,
) -> Result<ureq::http::Response<ureq::Body>, ExitCode>
where
    F: FnMut(&ProviderEvent),
{
    let agent = build_http_agent(timeout_sec);
    send_post_with_agent(
        &agent,
        tag,
        url,
        timeout_sec,
        extra_headers,
        body,
        false,
        sink,
    )
}

/// Send ONE HTTP POST request using a shared pooled `ureq::Agent` (supports coprocess keep-alive
/// and v1.1 `unsupported_media` non-retryable classification).
#[allow(clippy::too_many_arguments)]
pub fn send_post_with_agent<F>(
    agent: &ureq::Agent,
    tag: &str,
    url: &str,
    timeout_sec: u64,
    extra_headers: &[(String, String)],
    body: &Value,
    request_has_media: bool,
    sink: &mut F,
) -> Result<ureq::http::Response<ureq::Body>, ExitCode>
where
    F: FnMut(&ProviderEvent),
{
    let json_body = match serde_json::to_string(body) {
        Ok(s) => s,
        Err(err) => {
            let msg = format!("failed to serialize request body: {err}");
            sink(&ProviderEvent::Error {
                code: "serialize_error".into(),
                message: msg.clone(),
                retryable: false,
            });
            eprintln!("{tag}: {msg}");
            return Err(ExitCode::RuntimeError);
        }
    };

    let (connect, idle) = streaming_phase_timeouts(timeout_sec);
    let mut req = agent
        .post(url)
        .config()
        .timeout_global(None)
        .timeout_resolve(Some(connect))
        .timeout_connect(Some(connect))
        .timeout_send_request(Some(idle))
        .timeout_send_body(Some(idle))
        .timeout_recv_response(Some(idle))
        .timeout_per_read(Some(idle))
        .timeout_per_write(Some(idle))
        .http_status_as_error(false)
        .build()
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream");
    for (k, v) in extra_headers {
        req = req.header(k.as_str(), v.as_str());
    }

    let response = match req.send(json_body.as_bytes()) {
        Ok(resp) => resp,
        Err(err) => {
            let (code, retryable, exit) = match &err {
                ureq::Error::Timeout(phase) => {
                    // Only transient pre-request DNS/connect timeouts (capped at <=30s) retry;
                    // full-budget send/TTFB/read timeouts fail fast with exit 124.
                    let can_retry =
                        matches!(phase, ureq::Timeout::Resolve | ureq::Timeout::Connect);
                    ("timeout", can_retry, ExitCode::TimeoutOrBudget)
                }
                _ => ("network_error", true, ExitCode::RuntimeError),
            };
            let msg = err.to_string();
            sink(&ProviderEvent::Error {
                code: code.into(),
                message: msg.clone(),
                retryable,
            });
            eprintln!("{tag}: {msg}");
            return Err(exit);
        }
    };

    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        let err_body = response
            .into_body()
            .read_to_string()
            .unwrap_or_else(|_| "<unreadable error body>".into());
        let (code, retryable) = if status == 429 {
            ("rate_limit", true)
        } else if status == 408 || status == 529 || status >= 500 {
            ("server_error", true)
        } else if is_unsupported_media_error(status, &err_body, request_has_media) {
            (ERROR_CODE_UNSUPPORTED_MEDIA, false)
        } else {
            ("client_error", false)
        };
        let snippet: String = err_body.chars().take(512).collect();
        let msg = format!("HTTP {status}: {snippet}");
        sink(&ProviderEvent::Error {
            code: code.into(),
            message: msg.clone(),
            retryable,
        });
        eprintln!("{tag}: {msg}");
        return Err(ExitCode::RuntimeError);
    }

    Ok(response)
}

fn is_io_timeout(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::TimedOut
        || err
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<ureq::Error>())
            .is_some_and(|u| matches!(u, ureq::Error::Timeout(_)))
}

/// Emit a structured error when reading a non-streaming JSON body fails (distinguishing
/// per-read idle timeouts from broken connections).
pub fn emit_body_read_error<S>(tag: &str, err: &ureq::Error, sink: &mut S) -> ExitCode
where
    S: FnMut(&ProviderEvent),
{
    if matches!(err, ureq::Error::Timeout(_)) {
        let msg = format!("JSON response body idle timeout: {err}");
        sink(&ProviderEvent::Error {
            code: "timeout".into(),
            message: msg.clone(),
            retryable: false,
        });
        eprintln!("{tag}: {msg}");
        ExitCode::TimeoutOrBudget
    } else {
        let msg = format!("failed to read JSON response body: {err}");
        sink(&ProviderEvent::Error {
            code: "stream_interrupted".into(),
            message: msg.clone(),
            retryable: true,
        });
        eprintln!("{tag}: {msg}");
        ExitCode::RuntimeError
    }
}

/// Drive a standard Server-Sent Events (`text/event-stream`) line reader, invoking `on_frame`
/// with `(event_name, joined_data)` for each complete SSE frame.
///
/// Returns `Ok(Some(code))` if `on_frame` terminated early, `Ok(None)` on clean EOF,
/// `Err(ExitCode::TimeoutOrBudget)` on per-read idle timeout (emitting `timeout`),
/// or `Err(ExitCode::RuntimeError)` on stream I/O error (emitting `stream_interrupted`).
pub fn drive_sse_reader<R, F, S>(
    tag: &str,
    reader: R,
    sink: &mut S,
    on_frame: F,
) -> Result<Option<ExitCode>, ExitCode>
where
    R: BufRead,
    F: FnMut(&str, &str, &mut S) -> Option<ExitCode>,
    S: FnMut(&ProviderEvent),
{
    drive_sse_reader_with_heartbeat(tag, reader, DEFAULT_SSE_HEARTBEAT_INTERVAL, sink, on_frame)
}

/// Variant of [`drive_sse_reader`] with a configurable throttled heartbeat interval emitted
/// after complete SSE `data:` frames so long tool-call argument streams keep `anix-core` alive.
pub fn drive_sse_reader_with_heartbeat<R, F, S>(
    tag: &str,
    mut reader: R,
    heartbeat_interval: Duration,
    sink: &mut S,
    mut on_frame: F,
) -> Result<Option<ExitCode>, ExitCode>
where
    R: BufRead,
    F: FnMut(&str, &str, &mut S) -> Option<ExitCode>,
    S: FnMut(&ProviderEvent),
{
    let mut line = String::new();
    let mut event_name = String::new();
    let mut data_lines: Vec<String> = Vec::new();
    let mut last_heartbeat = Instant::now();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                if !data_lines.is_empty()
                    && let Some(exit) = on_frame(&event_name, &data_lines.join("\n"), sink)
                {
                    return Ok(Some(exit));
                }
                return Ok(None);
            }
            Ok(_) => {
                let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                if trimmed.is_empty() {
                    if !data_lines.is_empty() {
                        let data = data_lines.join("\n");
                        let ev = std::mem::take(&mut event_name);
                        data_lines.clear();
                        if let Some(exit) = on_frame(&ev, &data, sink) {
                            return Ok(Some(exit));
                        }
                        if !heartbeat_interval.is_zero()
                            && last_heartbeat.elapsed() >= heartbeat_interval
                        {
                            sink(&ProviderEvent::Heartbeat);
                            last_heartbeat = Instant::now();
                        }
                    } else {
                        event_name.clear();
                    }
                    continue;
                }

                if trimmed.starts_with(':') {
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix("event:") {
                    event_name = rest.trim().to_owned();
                } else if let Some(rest) = trimmed.strip_prefix("data:") {
                    data_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
                }
            }
            Err(err) => {
                if is_io_timeout(&err) {
                    let msg = format!("SSE stream idle timeout: {err}");
                    sink(&ProviderEvent::Error {
                        code: "timeout".into(),
                        message: msg.clone(),
                        retryable: false,
                    });
                    eprintln!("{tag}: {msg}");
                    return Err(ExitCode::TimeoutOrBudget);
                }
                let msg = format!("SSE stream read error: {err}");
                sink(&ProviderEvent::Error {
                    code: "stream_interrupted".into(),
                    message: msg.clone(),
                    retryable: true,
                });
                eprintln!("{tag}: {msg}");
                return Err(ExitCode::RuntimeError);
            }
        }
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

/// Standardized per-1M-token USD pricing discovered from upstream `/models` responses.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
}

impl ModelPricing {
    pub fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.output.is_none()
            && self.cache_read.is_none()
            && self.cache_write.is_none()
    }
}

/// Standardized model descriptor emitted by `anix-provider --list-models`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListedModel {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
}

/// Resolve the upstream `/models` discovery URL for a dialect and configured `base_url`.
pub fn models_endpoint_url(dialect: Dialect, base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    match dialect {
        Dialect::Anthropic => {
            let root = trimmed
                .strip_suffix("/messages")
                .or_else(|| trimmed.strip_suffix("/models"))
                .unwrap_or(trimmed);
            if root.ends_with("/v1") {
                format!("{root}/models")
            } else {
                format!("{root}/v1/models")
            }
        }
        Dialect::OpenAiCompat | Dialect::OpenAiResponses => {
            if trimmed.ends_with("/models") {
                trimmed.to_owned()
            } else {
                let root = trimmed
                    .strip_suffix("/chat/completions")
                    .or_else(|| trimmed.strip_suffix("/responses"))
                    .or_else(|| trimmed.strip_suffix("/messages"))
                    .unwrap_or(trimmed);
                format!("{root}/models")
            }
        }
    }
}

/// Strip URL query parameters and redact any API key occurrence before reporting errors.
pub fn sanitize_error_text(raw: &str, api_key: &str) -> String {
    let mut out = raw.to_owned();
    if !api_key.trim().is_empty() {
        out = out.replace(api_key.trim(), "[REDACTED]");
    }
    // Strip any `?key=...` / `&key=...` / `token=...` query fragments.
    if let Some(q) = out.find("?key=") {
        let end = out[q..]
            .find(char::is_whitespace)
            .map(|off| q + off)
            .unwrap_or(out.len());
        out.replace_range(q..end, "?key=[REDACTED]");
    }
    out
}

/// Fetch and standardize available models from the upstream `/models` endpoint.
pub fn fetch_models_http(dialect: Dialect, env: &ProviderEnv) -> Result<Vec<ListedModel>, String> {
    let url = models_endpoint_url(dialect, &env.base_url);
    let safe_url = url.split('?').next().unwrap_or(&url);
    let timeout = env.timeout_sec.clamp(1, 30);
    let agent = build_http_agent(timeout);

    let mut req = agent
        .get(&url)
        .config()
        .timeout_global(Some(Duration::from_secs(timeout)))
        .http_status_as_error(false)
        .build()
        .header("Accept", "application/json");

    match dialect {
        Dialect::Anthropic => {
            req = req.header("anthropic-version", "2023-06-01");
            if !env.api_key.trim().is_empty() {
                req = req.header("x-api-key", env.api_key.trim());
            }
        }
        Dialect::OpenAiCompat | Dialect::OpenAiResponses => {
            if !env.api_key.trim().is_empty() {
                req = req.header("Authorization", format!("Bearer {}", env.api_key.trim()));
            }
        }
    }

    let response = req.call().map_err(|err| {
        sanitize_error_text(&format!("GET {safe_url} failed: {err}"), &env.api_key)
    })?;
    let status = response.status().as_u16();
    let body_text = response.into_body().read_to_string().unwrap_or_default();

    if !(200..300).contains(&status) {
        let snippet: String = body_text.trim().chars().take(180).collect();
        let msg = if snippet.is_empty() {
            format!("HTTP {status} from {safe_url}")
        } else {
            format!("HTTP {status} from {safe_url}: {snippet}")
        };
        return Err(sanitize_error_text(&msg, &env.api_key));
    }

    let parsed: Value = serde_json::from_str(&body_text).map_err(|err| {
        sanitize_error_text(
            &format!("invalid JSON from {safe_url}: {err}"),
            &env.api_key,
        )
    })?;
    Ok(parse_models_response(&parsed))
}

/// Parse standardized [`ListedModel`] entries from OpenAI / Anthropic / OpenRouter / LiteLLM `/models` JSON.
pub fn parse_models_response(raw: &Value) -> Vec<ListedModel> {
    let items = raw
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| raw.get("models").and_then(Value::as_array))
        .or_else(|| raw.as_array());
    let Some(arr) = items else {
        return Vec::new();
    };

    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for item in arr {
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| item.get("name").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !seen.insert(id.to_owned()) {
            continue;
        }
        let context_length = item
            .get("context_length")
            .and_then(Value::as_u64)
            .or_else(|| item.get("context_window").and_then(Value::as_u64))
            .or_else(|| {
                item.get("top_provider")
                    .and_then(|tp| tp.get("context_length"))
                    .and_then(Value::as_u64)
            });
        let pricing = parse_model_pricing(item);
        out.push(ListedModel {
            id: id.to_owned(),
            context_length,
            pricing,
        });
    }
    out
}

fn parse_per_token_to_per_mtok(val: &Value) -> Option<f64> {
    let per_tok = match val {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !per_tok.is_finite() || per_tok < 0.0 {
        return None;
    }
    // Round to 6 decimal places in USD/1M to avoid IEEE float noise like 3.0000000000000004.
    let per_mtok = (per_tok * 1_000_000.0 * 1_000_000.0).round() / 1_000_000.0;
    Some(per_mtok)
}

fn parse_model_pricing(item: &Value) -> Option<ModelPricing> {
    let mut p = ModelPricing::default();
    if let Some(obj) = item.get("pricing").and_then(Value::as_object) {
        p.input = obj
            .get("prompt")
            .or_else(|| obj.get("input"))
            .and_then(parse_per_token_to_per_mtok);
        p.output = obj
            .get("completion")
            .or_else(|| obj.get("output"))
            .and_then(parse_per_token_to_per_mtok);
        p.cache_read = obj
            .get("input_cache_read")
            .or_else(|| obj.get("cache_read"))
            .and_then(parse_per_token_to_per_mtok);
        p.cache_write = obj
            .get("input_cache_write")
            .or_else(|| obj.get("cache_write"))
            .and_then(parse_per_token_to_per_mtok);
    }
    if p.input.is_none() {
        p.input = item
            .get("input_cost_per_token")
            .and_then(parse_per_token_to_per_mtok);
    }
    if p.output.is_none() {
        p.output = item
            .get("output_cost_per_token")
            .and_then(parse_per_token_to_per_mtok);
    }
    if p.cache_read.is_none() {
        p.cache_read = item
            .get("cache_read_input_token_cost")
            .and_then(parse_per_token_to_per_mtok);
    }
    if p.cache_write.is_none() {
        p.cache_write = item
            .get("cache_creation_input_token_cost")
            .and_then(parse_per_token_to_per_mtok);
    }
    if p.is_empty() { None } else { Some(p) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openrouter_models_pricing_and_context_length() {
        let raw = json!({
            "data": [
                {
                    "id": "anthropic/claude-sonnet-4.5",
                    "context_length": 200000,
                    "pricing": {
                        "prompt": "0.000003",
                        "completion": "0.000015",
                        "input_cache_read": "0.0000003",
                        "input_cache_write": "0.00000375"
                    }
                },
                {
                    "id": "openrouter/auto",
                    "pricing": { "prompt": "-1", "completion": "-1" }
                }
            ]
        });
        let models = parse_models_response(&raw);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "anthropic/claude-sonnet-4.5");
        assert_eq!(models[0].context_length, Some(200_000));
        let pr = models[0].pricing.as_ref().expect("pricing");
        assert_eq!(pr.input, Some(3.0));
        assert_eq!(pr.output, Some(15.0));
        assert_eq!(pr.cache_read, Some(0.3));
        assert_eq!(pr.cache_write, Some(3.75));
        assert!(models[1].pricing.is_none());
    }

    #[test]
    fn resolves_models_endpoint_urls_and_redacts_keys() {
        assert_eq!(
            models_endpoint_url(Dialect::OpenAiCompat, "https://api.openai.com/v1"),
            "https://api.openai.com/v1/models"
        );
        assert_eq!(
            models_endpoint_url(Dialect::OpenAiResponses, "https://x.io/v1/responses"),
            "https://x.io/v1/models"
        );
        assert_eq!(
            models_endpoint_url(Dialect::Anthropic, "https://api.anthropic.com"),
            "https://api.anthropic.com/v1/models"
        );
        assert_eq!(
            models_endpoint_url(Dialect::Anthropic, "https://api.anthropic.com/v1"),
            "https://api.anthropic.com/v1/models"
        );
        assert_eq!(
            sanitize_error_text("failed sk-secret-123 ?key=abc foo", "sk-secret-123"),
            "failed [REDACTED] ?key=[REDACTED] foo"
        );
    }

    #[test]
    fn parses_optional_usage_cost_including_byok_upstream() {
        assert_eq!(parse_optional_cost(&json!({"cost": 0.042})), Some(0.042));
        assert_eq!(
            parse_optional_cost(&json!({
                "cost": 0.0,
                "cost_details": { "upstream_inference_cost": 0.015 }
            })),
            Some(0.015)
        );
        assert_eq!(parse_optional_cost(&json!({"cost": -1.0})), None);
    }
}
