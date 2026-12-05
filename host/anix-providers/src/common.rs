//! Thin HTTP/SSE transport, environment loading, local media loader, and JSONL emitter
//! driving the `#![no_std]` [`anix_llm_codec`] for `anix-provider` (Sections 9.1 & 9.2).

use std::fs;
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use anix_llm_codec::{
    Auth, CodecError, Dialect, EncodeOptions, EncodedHttpRequest, ListedModel, ResolvedMedia,
    ResponseKind, StreamDecoder, classify_http_error, decode_models_response, encode_ir_stream,
    encode_models_request, required_media, sanitize_error_text,
};
use anix_proto::exit_code::ExitCode;
use anix_proto::ir::{ALLOWED_MEDIA_MIMES, IrStream};
use anix_proto::provider::{ProviderEvent, ProviderMode};
use thiserror::Error;

/// Errors raised while preparing a Canonical IR v1 stream for upstream HTTP delivery.
#[derive(Debug, Error)]
pub enum TranslateError {
    #[error("model is missing in both request and environment")]
    MissingModel,
    #[error("media file not found or unreadable at `{path}`: {source}")]
    MediaNotFound {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("unsupported media MIME type `{0}`")]
    UnsupportedMime(String),
    #[error("failed to encode upstream request: {0}")]
    Encode(String),
}

impl TranslateError {
    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::MissingModel => "model_missing",
            Self::MediaNotFound { .. } => "media_not_found",
            Self::UnsupportedMime(_) => "unsupported_media_mime",
            Self::Encode(_) => "serialize_error",
        }
    }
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

/// Emit a single JSONL [`ProviderEvent`] to `stdout` and flush immediately.
pub fn emit_event(event: &ProviderEvent) {
    if let Ok(line) = serde_json::to_string(event) {
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

/// Load all filesystem-backed media attachments referenced by `stream` ahead of Sans-I/O encoding.
pub fn resolve_stream_media(stream: &IrStream) -> Result<ResolvedMedia, TranslateError> {
    let mut resolved = ResolvedMedia::new();
    for media in required_media(&stream.messages) {
        if !ALLOWED_MEDIA_MIMES.contains(&media.mime.as_str()) {
            return Err(TranslateError::UnsupportedMime(media.mime.clone()));
        }
        if media.path.starts_with("data:") {
            continue;
        }
        let bytes = fs::read(&media.path).map_err(|source| TranslateError::MediaNotFound {
            path: media.path.clone(),
            source,
        })?;
        resolved.insert_bytes(&media.path, bytes);
    }
    Ok(resolved)
}

/// Encode a validated [`IrStream`] into an [`EncodedHttpRequest`] using local filesystem media.
pub fn prepare_http_request(
    dialect: Dialect,
    env: &ProviderEnv,
    stream: &IrStream,
) -> Result<EncodedHttpRequest, TranslateError> {
    let media = resolve_stream_media(stream)?;
    let opts = EncodeOptions {
        base_url: Some(&env.base_url),
        api_key: Some(&env.api_key),
        auth: None,
        model: Some(&env.model),
        session_id: env.session_id.as_deref(),
        browser_direct: false,
        extra_headers: Vec::new(),
    };
    encode_ir_stream(dialect, stream, &opts, &media).map_err(|err| match err {
        CodecError::MissingModel => TranslateError::MissingModel,
        CodecError::UnsupportedMime(m) => TranslateError::UnsupportedMime(m),
        CodecError::MediaNotFound { path } => TranslateError::MediaNotFound {
            path,
            source: io::Error::new(io::ErrorKind::NotFound, "media not resolved"),
        },
        CodecError::InvalidJson(msg) => TranslateError::Encode(msg),
    })
}

/// Execute one prepared [`EncodedHttpRequest`] using a pooled `ureq::Agent` and stream decoded
/// [`ProviderEvent`]s into `sink`.
pub fn execute_encoded_with_agent<F>(
    agent: &ureq::Agent,
    dialect: Dialect,
    timeout_sec: u64,
    encoded: &EncodedHttpRequest,
    mut sink: F,
) -> ExitCode
where
    F: FnMut(&ProviderEvent),
{
    let tag = dialect.bin_name();
    for warning in &encoded.warnings {
        eprintln!("{tag}: warning: {warning}");
    }

    let (connect, idle) = streaming_phase_timeouts(timeout_sec);
    let mut req = agent
        .post(&encoded.url)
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
        .build();
    for (k, v) in &encoded.headers {
        req = req.header(k.as_str(), v.as_str());
    }

    let response = match req.send(encoded.body.as_bytes()) {
        Ok(resp) => resp,
        Err(err) => {
            let (code, retryable, exit) = match &err {
                ureq::Error::Timeout(phase) => {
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
            return exit;
        }
    };

    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        let err_body = response
            .into_body()
            .read_to_string()
            .unwrap_or_else(|_| "<unreadable error body>".into());
        let ev = classify_http_error(status, &err_body, encoded.has_media);
        if let ProviderEvent::Error { ref message, .. } = ev {
            eprintln!("{tag}: {message}");
        }
        sink(&ev);
        return ExitCode::RuntimeError;
    }

    let owned_headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|val| (k.as_str().to_owned(), val.to_owned()))
        })
        .collect();
    let header_refs: Vec<(&str, &str)> = owned_headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let mut decoder = StreamDecoder::new(dialect);
    let kind = decoder.on_response_headers(&header_refs);

    if kind == ResponseKind::Json {
        let raw = match response.into_body().read_to_string() {
            Ok(s) => s,
            Err(err) => return emit_body_read_error(tag, &err, &mut sink),
        };
        let mut events = Vec::new();
        decoder.feed(raw.as_bytes(), &mut events);
        decoder.finish(&mut events);
        emit_decoded_events(tag, &events, &mut sink);
        return if decoder.had_error() {
            ExitCode::RuntimeError
        } else {
            ExitCode::Success
        };
    }

    let heartbeat_interval = heartbeat_interval_for_timeout(timeout_sec);
    let mut last_heartbeat = Instant::now();
    let mut reader = response.into_body().into_reader();
    let mut buf = [0u8; 4096];
    let mut events = Vec::new();

    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                events.clear();
                decoder.finish(&mut events);
                emit_decoded_events(tag, &events, &mut sink);
                return if decoder.had_error() {
                    ExitCode::RuntimeError
                } else {
                    ExitCode::Success
                };
            }
            Ok(n) => {
                events.clear();
                let report = decoder.feed(&buf[..n], &mut events);
                emit_decoded_events(tag, &events, &mut sink);
                if report.terminated {
                    return if report.had_error {
                        ExitCode::RuntimeError
                    } else {
                        ExitCode::Success
                    };
                }
                if report.frames_processed > 0
                    && !heartbeat_interval.is_zero()
                    && last_heartbeat.elapsed() >= heartbeat_interval
                {
                    sink(&ProviderEvent::Heartbeat);
                    last_heartbeat = Instant::now();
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
                    return ExitCode::TimeoutOrBudget;
                }
                let msg = format!("SSE stream read error: {err}");
                sink(&ProviderEvent::Error {
                    code: "stream_interrupted".into(),
                    message: msg.clone(),
                    retryable: true,
                });
                eprintln!("{tag}: {msg}");
                return ExitCode::RuntimeError;
            }
        }
    }
}

fn emit_decoded_events<F>(tag: &str, events: &[ProviderEvent], sink: &mut F)
where
    F: FnMut(&ProviderEvent),
{
    for ev in events {
        if let ProviderEvent::Error { message, .. } = ev {
            eprintln!("{tag}: {message}");
        }
        sink(ev);
    }
}

fn is_io_timeout(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::TimedOut
        || err
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<ureq::Error>())
            .is_some_and(|u| matches!(u, ureq::Error::Timeout(_)))
}

fn emit_body_read_error<S>(tag: &str, err: &ureq::Error, sink: &mut S) -> ExitCode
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

/// Fetch and standardize available models from the upstream `/models` endpoint.
pub fn fetch_models_http(dialect: Dialect, env: &ProviderEnv) -> Result<Vec<ListedModel>, String> {
    let encoded = encode_models_request(
        dialect,
        Some(&env.base_url),
        Auth::for_dialect(dialect, &env.api_key),
        false,
    );
    let safe_url = encoded.url.split('?').next().unwrap_or(&encoded.url);
    let timeout = env.timeout_sec.clamp(1, 30);
    let agent = build_http_agent(timeout);

    let mut req = agent
        .get(&encoded.url)
        .config()
        .timeout_global(Some(Duration::from_secs(timeout)))
        .http_status_as_error(false)
        .build();
    for (k, v) in &encoded.headers {
        req = req.header(k.as_str(), v.as_str());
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

    decode_models_response(&body_text).map_err(|err| {
        sanitize_error_text(
            &format!("invalid JSON from {safe_url}: {err}"),
            &env.api_key,
        )
    })
}
