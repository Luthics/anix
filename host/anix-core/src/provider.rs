//! External Provider adapter runner supporting persistent `coprocess` mode (v1.1 default,
//! reusing HTTP/TLS pools across turns) and legacy `oneshot` mode, with pure event-driven
//! stdout reading and exponential backoff retries (`1s / 2s / 4s`) (v1.1 §§6.3 & 9.2).

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anix_kernel::ProviderTurn;
pub use anix_kernel::ProviderTurnResult;
use anix_proto::exit_code::ExitCode;
use anix_proto::ir::{IrMessage, IrStream, StderrMode};
use anix_proto::provider::{ProviderEvent, ProviderMode, ProviderRequestEnvelope, TokenUsage};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::config::{AgentPaths, ModelTarget, ProviderConfig, ResolvedConfig};
use crate::fd::StderrTracker;
use crate::platform::{
    self, ChildWaitOutcome, InterruptibleLineReader, IsolatedChild, ReadLineOutcome,
};
use crate::signal::SignalState;
use crate::strict_modes::{self, StrictModeError};
use crate::trace::Tracer;

const RETRY_DELAYS_SEC: &[u64] = &[1, 2, 4];
const COPROCESS_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// Small grace window above `timeout_sec` on `anix-core`'s sliding idle deadline so
/// `anix-providers`' own HTTP phase/per-read timeout reports a structured error while
/// keeping the persistent coprocess alive in `ProviderPool`.
const CORE_IDLE_GRACE: Duration = Duration::from_millis(500);

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error(transparent)]
    StrictMode(#[from] StrictModeError),
    #[error("provider `{provider}` timed out after {timeout_sec}s")]
    Timeout {
        provider: String,
        timeout_sec: u64,
        had_output: bool,
    },
    #[error("provider `{provider}` truncated before producing output: {message}")]
    OutputTruncatedEmpty {
        provider: String,
        message: String,
        usage: Option<Box<TokenUsage>>,
    },
    #[error("interrupted by signal")]
    Interrupted(ExitCode),
    #[error("provider `{provider}` failed: {message}")]
    Failed {
        provider: String,
        code: String,
        message: String,
        retryable: bool,
        had_output: bool,
        usage: Option<Box<TokenUsage>>,
    },
}

impl ProviderError {
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::StrictMode(e) => e.exit_code(),
            Self::Timeout { .. } | Self::OutputTruncatedEmpty { .. } => ExitCode::TimeoutOrBudget,
            Self::Interrupted(code) => *code,
            Self::Failed { .. } => ExitCode::RuntimeError,
        }
    }

    pub fn usage(&self) -> Option<TokenUsage> {
        match self {
            Self::OutputTruncatedEmpty { usage, .. } | Self::Failed { usage, .. } => {
                usage.as_deref().copied()
            }
            Self::StrictMode(_) | Self::Timeout { .. } | Self::Interrupted(_) => None,
        }
    }

    /// Short machine-readable error code for fallback traces and diagnostics.
    pub fn error_code(&self) -> &str {
        match self {
            Self::StrictMode(_) => "strict_mode",
            Self::Timeout { .. } => "timeout",
            Self::OutputTruncatedEmpty { .. } => "output_truncated_empty",
            Self::Interrupted(_) => "interrupted",
            Self::Failed { code, .. } => code.as_str(),
        }
    }

    /// Returns `true` iff it is strictly safe and semantically valid to fall back to the next
    /// target in a `[routes]` chain:
    /// 1. ZERO output deltas / tool calls were emitted on the failed attempt (never stitch two models);
    /// 2. The failure is an endpoint availability / quota / auth / transport failure (never signal
    ///    interruption, StrictModes violation, or malformed-request 400).
    pub fn can_fallback(&self) -> bool {
        match self {
            Self::Timeout { had_output, .. } => !had_output,
            Self::Failed {
                had_output: false,
                retryable,
                code,
                ..
            } => {
                *retryable
                    || matches!(
                        code.as_str(),
                        "auth_error"
                            | "authentication_error"
                            | "permission_error"
                            | "payment_required"
                            | "billing_error"
                            | "not_found"
                            | "rate_limit"
                            | "server_error"
                            | "http_401"
                            | "http_402"
                            | "http_403"
                            | "http_404"
                            | "http_408"
                            | "http_429"
                            | "missing_api_key"
                            | "spawn_error"
                            | "io_error"
                            | "protocol_error"
                            | "transport_error"
                            | "timeout"
                    )
            }
            Self::Failed {
                had_output: true, ..
            }
            | Self::StrictMode(_)
            | Self::OutputTruncatedEmpty { .. }
            | Self::Interrupted(_) => false,
        }
    }
}

struct CoprocessHandle {
    child: IsolatedChild,
    stdin: Option<ChildStdin>,
    stdout: InterruptibleLineReader,
    stderr_buf: Arc<Mutex<String>>,
}

impl CoprocessHandle {
    fn spawn(
        bin_path: &Path,
        provider_cfg: &ProviderConfig,
        model: &str,
        api_key: &str,
        session_id: &str,
        cwd: &Path,
    ) -> io::Result<Self> {
        let mut cmd = Command::new(bin_path);
        cmd.args(&provider_cfg.args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("ANIX_PROVIDER_BASE_URL", &provider_cfg.base_url)
            .env("ANIX_PROVIDER_API_KEY", api_key)
            .env(
                "ANIX_PROVIDER_TIMEOUT_SEC",
                provider_cfg.timeout_sec.to_string(),
            )
            .env("ANIX_MODEL", model)
            .env("ANIX_PROVIDER_MODE", ProviderMode::Coprocess.as_str())
            .env("ANIX_SESSION_ID", session_id);

        let mut child = platform::spawn_isolated_child(&mut cmd, None)?;
        let stdin = child.take_stdin();
        let stdout_pipe = child
            .take_stdout()
            .ok_or_else(|| io::Error::other("coprocess stdout pipe missing"))?;
        let stderr_pipe = child.take_stderr();

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_clone = Arc::clone(&stderr_buf);
        thread::spawn(move || {
            let Some(mut pipe) = stderr_pipe else {
                return;
            };
            let mut chunk = [0u8; 4096];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut guard) = stderr_clone.lock() {
                            guard.push_str(&String::from_utf8_lossy(&chunk[..n]));
                            // Keep bounded recent stderr (last 16 KiB) to avoid unbounded growth in long `--inbox` sessions.
                            if guard.len() > 16 * 1024 {
                                let keep_from = guard.len() - 8 * 1024;
                                let mut idx = keep_from;
                                while !guard.is_char_boundary(idx) && idx < guard.len() {
                                    idx += 1;
                                }
                                guard.drain(..idx);
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            child,
            stdin,
            stdout: InterruptibleLineReader::new(stdout_pipe),
            stderr_buf,
        })
    }

    fn take_stderr_snapshot(&self) -> String {
        self.stderr_buf
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }

    fn clear_stderr(&self) {
        if let Ok(mut g) = self.stderr_buf.lock() {
            g.clear();
        }
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn shutdown_graceful(mut self) {
        // Drop `stdin` to send EOF to the coprocess (v1.1 §9.2).
        drop(self.stdin.take());
        let deadline = Instant::now() + COPROCESS_SHUTDOWN_GRACE;
        match self.child.wait_until(Some(deadline), None) {
            Ok(ChildWaitOutcome::Exited(_)) => {}
            _ => {
                let _ = self.child.terminate_and_wait(Duration::from_secs(1));
            }
        }
    }

    fn terminate_now(mut self) {
        drop(self.stdin.take());
        let _ = self.child.terminate_and_wait(Duration::from_secs(3));
    }
}

/// Session-scoped pool of persistent Provider coprocesses (v1.1 §9.2).
#[derive(Default)]
pub struct ProviderPool {
    coprocesses: BTreeMap<(String, PathBuf, Vec<String>, String), CoprocessHandle>,
    next_req_id: u64,
}

impl std::fmt::Debug for ProviderPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderPool")
            .field("active_coprocesses", &self.coprocesses.len())
            .field("next_req_id", &self.next_req_id)
            .finish()
    }
}

impl ProviderPool {
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_request_id(&mut self) -> String {
        self.next_req_id = self.next_req_id.saturating_add(1);
        format!("req_{}", self.next_req_id)
    }

    /// Gracefully close all persistent coprocesses (send stdin EOF and wait for clean exit 0).
    pub fn shutdown(&mut self) {
        let handles = std::mem::take(&mut self.coprocesses);
        for (_, handle) in handles {
            handle.shutdown_graceful();
        }
    }
}

impl Drop for ProviderPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct SingleAttemptFailure {
    code: String,
    message: String,
    retryable: bool,
    timed_out: bool,
    output_truncated_empty: bool,
    interrupted: Option<ExitCode>,
    provider_stderr: String,
    partial_text: String,
    partial_reasoning: String,
    last_delta_ts: Option<String>,
    usage: Option<TokenUsage>,
    elapsed_ms: u64,
}

/// How assistant `text_delta` frames are rendered during a Provider turn (v1.2.0 §4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextStreamMode {
    /// Stream `text_delta` to `fd 2` (`stderr`) when `stderr_mode == Auto`; silent otherwise.
    /// Used for `output=explicit`, `output=none`, and internal compactor calls.
    StderrIfAuto,
    /// Stream `text_delta` directly to `fd 1` (`stdout`) in real time (no `fd 2` echo).
    /// Used for `output=reply` + `shell=none` (`tools: []`).
    StdoutDirect,
    /// Buffer `text_delta` in memory until `done` (`reasoning_delta` still streams live to `fd 2`).
    /// Caller writes buffered text to `fd 1` on final reply (`tool_calls.is_empty()`), or flushes
    /// to `fd 2` on intermediate tool turn / abnormal termination.
    /// Used for `output=reply` + `shell!=none`.
    BufferForReply,
    /// Suppress stdout/stderr AND `--trace-fd` streaming deltas (`text_delta`, `reasoning_delta`,
    /// `llm_request_start`, `llm_response`). Used for internal non-user-facing compactor / auto-fold
    /// calls so internal summaries never leak into user scrollback or corrupt UI streaming state.
    Silent,
}

/// Invoke an ordered `[routes]` target list (or single pinned `<provider>/<model>` target) for
/// one turn, deterministically falling back ONLY when `err.can_fallback()` holds (zero output
/// emitted and upstream endpoint unavailable / rate-limited / unauthorized).
///
/// Returns `(result, actual_serving_target)`.
#[allow(clippy::too_many_arguments)]
pub fn invoke_route(
    route_label: &str,
    targets: &[ModelTarget],
    cfg: &ResolvedConfig,
    session_id: &str,
    stream: &IrStream,
    stream_to_stderr: bool,
    text_stream_mode: TextStreamMode,
    signals: &SignalState,
    pool: &mut ProviderPool,
    stderr_tracker: &StderrTracker,
    tracer: &mut Tracer,
) -> Result<(ProviderTurnResult, ModelTarget, usize), ProviderError> {
    debug_assert!(!targets.is_empty(), "route targets must be non-empty");
    let primary_provider = &cfg.provider;

    for (idx, target) in targets.iter().enumerate() {
        let Some(provider_cfg) = cfg.providers.get(&target.provider) else {
            return Err(ProviderError::Failed {
                provider: target.provider.clone(),
                code: "unknown_provider".into(),
                message: format!("provider `{}` is not defined", target.provider),
                retryable: false,
                had_output: false,
                usage: None,
            });
        };

        let adjusted_stream;
        let effective_stream = if idx > 0 || target.provider != *primary_provider {
            let mut s = stream.clone();
            s.header.params = cfg.effective_params_for(&target.provider);
            if idx > 0 && target.provider != targets[0].provider {
                for msg in &mut s.messages {
                    if let IrMessage::Assistant {
                        provider_opaque, ..
                    } = msg
                    {
                        *provider_opaque = None;
                    }
                }
            }
            adjusted_stream = s;
            &adjusted_stream
        } else {
            stream
        };

        match invoke_provider(
            provider_cfg,
            &target.model,
            session_id,
            effective_stream,
            &cfg.paths,
            cfg.stderr,
            stream_to_stderr,
            text_stream_mode,
            signals,
            pool,
            stderr_tracker,
            tracer,
        ) {
            Ok(result) => return Ok((result, target.clone(), idx)),
            Err(err) if idx + 1 < targets.len() && err.can_fallback() => {
                let next = &targets[idx + 1];
                let code = err.error_code().to_owned();
                let mut fields = Map::new();
                fields.insert("route".into(), Value::String(route_label.to_owned()));
                fields.insert(
                    "from_provider".into(),
                    Value::String(target.provider.clone()),
                );
                fields.insert("from_model".into(), Value::String(target.model.clone()));
                fields.insert("to_provider".into(), Value::String(next.provider.clone()));
                fields.insert("to_model".into(), Value::String(next.model.clone()));
                fields.insert("code".into(), Value::String(code.clone()));
                fields.insert("message".into(), Value::String(err.to_string()));
                tracer.emit_event("provider_fallback", fields);

                if stream_to_stderr && cfg.stderr == StderrMode::Auto {
                    stderr_tracker.writeln_dim_if_tty(&format!(
                        "[anix] route `{route_label}`: `{target}` failed ({code}) — falling back to `{next}`"
                    ));
                }
            }
            Err(err) => return Err(err),
        }
    }

    unreachable!("non-empty targets loop always returns")
}

/// Invoke the configured Provider adapter (in `coprocess` or `oneshot` mode) with
/// deterministic exponential backoff retries (`1s / 2s / 4s`) on retryable errors.
#[allow(clippy::too_many_arguments)]
pub fn invoke_provider(
    provider_cfg: &ProviderConfig,
    model: &str,
    session_id: &str,
    stream: &IrStream,
    paths: &AgentPaths,
    stderr_mode: StderrMode,
    stream_to_stderr: bool,
    text_stream_mode: TextStreamMode,
    signals: &SignalState,
    pool: &mut ProviderPool,
    stderr_tracker: &StderrTracker,
    tracer: &mut Tracer,
) -> Result<ProviderTurnResult, ProviderError> {
    let bin_path = paths.resolve_component_bin(&provider_cfg.bin);
    strict_modes::verify_file(&bin_path)?;

    let ir_jsonl = if provider_cfg.mode == ProviderMode::Oneshot || tracer.is_enabled() {
        stream.to_jsonl().map_err(|e| ProviderError::Failed {
            provider: provider_cfg.name.clone(),
            code: "serialization_error".into(),
            message: format!("failed to serialize Canonical IR: {e}"),
            retryable: false,
            had_output: false,
            usage: None,
        })?
    } else {
        String::new()
    };

    if tracer.is_enabled() {
        let mut wire = Map::new();
        wire.insert("provider".into(), Value::String(provider_cfg.name.clone()));
        wire.insert("model".into(), Value::String(model.to_owned()));
        wire.insert(
            "mode".into(),
            Value::String(provider_cfg.mode.as_str().into()),
        );
        wire.insert("ir_jsonl".into(), Value::String(ir_jsonl.clone()));
        tracer.emit_wire("wire_ir_request", wire);
    }

    let (api_key, _) = provider_cfg.resolve_api_key();

    let max_attempts = 1 + RETRY_DELAYS_SEC.len();
    let mut accumulated_failed_usage = TokenUsage::default();
    let mut saw_failed_usage = false;
    for attempt in 1..=max_attempts {
        if let Some(code) = signals.termination_exit_code() {
            return Err(ProviderError::Interrupted(code));
        }

        if text_stream_mode != TextStreamMode::Silent {
            let mut req_fields = Map::new();
            req_fields.insert("provider".into(), Value::String(provider_cfg.name.clone()));
            req_fields.insert("model".into(), Value::String(model.to_owned()));
            req_fields.insert(
                "mode".into(),
                Value::String(provider_cfg.mode.as_str().into()),
            );
            req_fields.insert("attempt".into(), Value::from(attempt as u64));
            req_fields.insert("messages".into(), Value::from(stream.messages.len() as u64));
            tracer.emit_event("llm_request_start", req_fields);
        }

        let attempt_result = match provider_cfg.mode {
            ProviderMode::Coprocess => run_coprocess_attempt(
                pool,
                &bin_path,
                provider_cfg,
                model,
                &api_key,
                session_id,
                stream,
                &paths.cwd,
                stderr_mode,
                stream_to_stderr,
                text_stream_mode,
                signals,
                stderr_tracker,
                tracer,
            ),
            ProviderMode::Oneshot => run_oneshot_attempt(
                &bin_path,
                provider_cfg,
                model,
                &api_key,
                session_id,
                &ir_jsonl,
                &paths.cwd,
                stderr_mode,
                stream_to_stderr,
                text_stream_mode,
                signals,
                stderr_tracker,
                tracer,
            ),
        };

        match attempt_result {
            Ok(result) => {
                if text_stream_mode != TextStreamMode::Silent {
                    let mut resp_fields = Map::new();
                    resp_fields.insert("provider".into(), Value::String(provider_cfg.name.clone()));
                    resp_fields.insert(
                        "finish_reason".into(),
                        Value::String(result.finish_reason.clone()),
                    );
                    resp_fields.insert(
                        "tool_calls".into(),
                        Value::from(result.tool_calls.len() as u64),
                    );
                    if let Some(u) = result.usage
                        && let Ok(val) = serde_json::to_value(u.normalized_5())
                    {
                        resp_fields.insert("usage".into(), val);
                    }
                    tracer.emit_event("llm_response", resp_fields);
                }
                return Ok(result);
            }
            Err(fail) => {
                // v1.2.0 §4.1: If buffered `output=reply` text was accumulated before an error,
                // timeout, or interruption, flush it to `fd 2` (if `stderr=auto`) and keep `fd 1` clean.
                if text_stream_mode == TextStreamMode::BufferForReply
                    && stream_to_stderr
                    && stderr_mode == StderrMode::Auto
                    && !fail.partial_text.is_empty()
                {
                    stderr_tracker.writeln_dim_if_tty(&fail.partial_text);
                }

                if let Some(code) = fail.interrupted {
                    return Err(ProviderError::Interrupted(code));
                }

                if let Some(ref u) = fail.usage {
                    accumulated_failed_usage.add_assign(u);
                    saw_failed_usage = true;
                }

                // Section 9.5: Persist rich `provider_error` trace on every failure/retry.
                let mut err_fields = Map::new();
                err_fields.insert("provider".into(), Value::String(provider_cfg.name.clone()));
                err_fields.insert("code".into(), Value::String(fail.code.clone()));
                err_fields.insert("message".into(), Value::String(fail.message.clone()));
                err_fields.insert("attempt".into(), Value::from(attempt as u64));
                err_fields.insert("retryable".into(), Value::Bool(fail.retryable));
                err_fields.insert("elapsed_ms".into(), Value::from(fail.elapsed_ms));
                err_fields.insert(
                    "provider_stderr".into(),
                    Value::String(fail.provider_stderr.clone()),
                );
                if !fail.partial_text.is_empty() {
                    err_fields.insert(
                        "partial_text".into(),
                        Value::String(fail.partial_text.clone()),
                    );
                }
                if !fail.partial_reasoning.is_empty() {
                    err_fields.insert(
                        "partial_reasoning".into(),
                        Value::String(fail.partial_reasoning.clone()),
                    );
                }
                if let Some(ref ts) = fail.last_delta_ts {
                    err_fields.insert("last_delta_ts".into(), Value::String(ts.clone()));
                }
                if let Some(u) = fail.usage
                    && let Ok(val) = serde_json::to_value(u.normalized_5())
                {
                    err_fields.insert("usage".into(), val);
                }
                tracer.emit_event("provider_error", err_fields);

                let had_output = !fail.partial_text.is_empty()
                    || !fail.partial_reasoning.is_empty()
                    || fail.last_delta_ts.is_some();

                if fail.timed_out {
                    return Err(ProviderError::Timeout {
                        provider: provider_cfg.name.clone(),
                        timeout_sec: provider_cfg.timeout_sec,
                        had_output,
                    });
                }

                if fail.output_truncated_empty {
                    return Err(ProviderError::OutputTruncatedEmpty {
                        provider: provider_cfg.name.clone(),
                        message: fail.message,
                        usage: saw_failed_usage.then(|| Box::new(accumulated_failed_usage)),
                    });
                }

                if fail.retryable && !had_output && attempt < max_attempts {
                    let delay = RETRY_DELAYS_SEC[attempt - 1];
                    if stream_to_stderr && stderr_mode == StderrMode::Auto {
                        stderr_tracker.writeln_line(&format!(
                            "[anix] provider `{}` error ({}) — retrying in {}s (attempt {}/{})",
                            provider_cfg.name,
                            fail.code,
                            delay,
                            attempt,
                            RETRY_DELAYS_SEC.len()
                        ));
                    }
                    if platform::sleep_or_signal(
                        Duration::from_secs(delay),
                        signals.wakeup_handle(),
                    ) {
                        signals.drain_wakeup();
                        if let Some(code) = signals.termination_exit_code() {
                            return Err(ProviderError::Interrupted(code));
                        }
                    }
                    continue;
                }

                if fail.code == "timeout" {
                    return Err(ProviderError::Timeout {
                        provider: provider_cfg.name.clone(),
                        timeout_sec: provider_cfg.timeout_sec,
                        had_output,
                    });
                }

                let detail = if !fail.provider_stderr.trim().is_empty() {
                    format!("{} | stderr: {}", fail.message, fail.provider_stderr.trim())
                } else {
                    fail.message
                };
                return Err(ProviderError::Failed {
                    provider: provider_cfg.name.clone(),
                    code: fail.code,
                    message: detail,
                    retryable: fail.retryable,
                    had_output,
                    usage: saw_failed_usage.then(|| Box::new(accumulated_failed_usage)),
                });
            }
        }
    }

    Err(ProviderError::Failed {
        provider: provider_cfg.name.clone(),
        code: "retries_exhausted".into(),
        message: "provider retry attempts exhausted".into(),
        retryable: true,
        had_output: false,
        usage: saw_failed_usage.then(|| Box::new(accumulated_failed_usage)),
    })
}

/// Shared event accumulator used across both `coprocess` and `oneshot` turns.
struct TurnAccumulator {
    turn: ProviderTurn,
    last_delta_ts: Option<String>,
    in_dim_ansi: bool,
    ansi_stderr: bool,
    render_stderr: bool,
    text_stream_mode: TextStreamMode,
    wrote_stdout_direct: bool,
}

/// Outcome of consuming a single line from a Provider adapter's `stdout`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConsumeOutcome {
    /// Blank or non-JSON line — does NOT refresh the sliding idle deadline.
    Ignored,
    /// Valid streaming progress frame (`text_delta`, `reasoning_delta`, `tool_call`,
    /// `usage`, `opaque`, `heartbeat`) — refreshes the sliding idle deadline.
    Activity,
    /// Terminal frame (`done` or `error`) — concludes the turn.
    Terminal,
}

impl TurnAccumulator {
    fn new(
        stderr_mode: StderrMode,
        stream_to_stderr: bool,
        text_stream_mode: TextStreamMode,
    ) -> Self {
        Self {
            turn: ProviderTurn::default(),
            last_delta_ts: None,
            in_dim_ansi: false,
            ansi_stderr: anix_os::supports_ansi(anix_os::StdStream::Stderr),
            render_stderr: stream_to_stderr && stderr_mode == StderrMode::Auto,
            text_stream_mode,
            wrote_stdout_direct: false,
        }
    }

    /// Process one raw JSONL line from Provider `stdout`.
    fn consume_line(
        &mut self,
        raw_line: &str,
        stderr_tracker: &StderrTracker,
        tracer: &mut Tracer,
    ) -> ConsumeOutcome {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            return ConsumeOutcome::Ignored;
        }
        if tracer.is_enabled() {
            let mut wf = Map::new();
            wf.insert("line".into(), Value::String(trimmed.to_owned()));
            tracer.emit_wire("wire_provider_frame", wf);
        }
        let Ok(event) = serde_json::from_str::<ProviderEvent>(trimmed) else {
            return ConsumeOutcome::Ignored;
        };
        match &event {
            ProviderEvent::ReasoningDelta { text: delta } => {
                self.last_delta_ts = Some(anix_os::timestamp_rfc3339_utc());
                if self.text_stream_mode != TextStreamMode::Silent {
                    tracer.emit_delta("reasoning_delta", delta);
                    self.write_stderr_delta(delta, stderr_tracker);
                }
            }
            ProviderEvent::TextDelta { text: delta } => {
                self.last_delta_ts = Some(anix_os::timestamp_rfc3339_utc());
                if self.text_stream_mode != TextStreamMode::Silent {
                    tracer.emit_delta("text_delta", delta);
                }
                match self.text_stream_mode {
                    TextStreamMode::StderrIfAuto => self.write_stderr_delta(delta, stderr_tracker),
                    TextStreamMode::StdoutDirect => self.write_stdout_delta(delta, stderr_tracker),
                    TextStreamMode::BufferForReply | TextStreamMode::Silent => {}
                }
            }
            _ => {}
        }
        if self.turn.ingest(event) {
            ConsumeOutcome::Terminal
        } else {
            ConsumeOutcome::Activity
        }
    }

    fn write_stdout_delta(&mut self, delta: &str, stderr_tracker: &StderrTracker) {
        if delta.is_empty() {
            return;
        }
        if !self.wrote_stdout_direct {
            // Cleanly close any preceding dimmed reasoning stream on `fd 2` before streaming `fd 1`.
            self.finish_stderr_stream(stderr_tracker);
            self.wrote_stdout_direct = true;
        }
        let mut out = io::stdout().lock();
        let _ = out.write_all(delta.as_bytes());
        let _ = out.flush();
    }

    fn write_stderr_delta(&mut self, delta: &str, stderr_tracker: &StderrTracker) {
        if !self.render_stderr || delta.is_empty() {
            return;
        }
        let mut err = io::stderr().lock();
        if self.ansi_stderr {
            if !self.in_dim_ansi {
                let _ = err.write_all(b"\x1b[2m");
                self.in_dim_ansi = true;
            }
            let _ = err.write_all(delta.as_bytes());
            let _ = err.flush();
        } else {
            anix_os::with_native_stderr_style(|| {
                let _ = err.write_all(delta.as_bytes());
                let _ = err.flush();
            });
        }
        stderr_tracker.note_bytes(delta.as_bytes());
    }

    /// Close ANSI Dim styling cleanly before any trailing newline (v1.1 §4.1).
    fn finish_stderr_stream(&mut self, stderr_tracker: &StderrTracker) {
        if self.in_dim_ansi {
            let mut err = io::stderr().lock();
            let _ = err.write_all(b"\x1b[0m");
            let _ = err.flush();
            self.in_dim_ansi = false;
        }
        if self.render_stderr {
            stderr_tracker.ensure_newline();
        }
    }

    fn finalize_ok(
        self,
        started: Instant,
        provider_stderr: String,
    ) -> Result<ProviderTurnResult, Box<SingleAttemptFailure>> {
        if !self.turn.has_output() {
            let finish_reason = self.turn.finish_reason.unwrap_or_else(|| "stop".into());
            let is_length = matches!(finish_reason.as_str(), "length" | "max_tokens");
            let (code, message, retryable) = if is_length {
                (
                    "output_truncated_empty".into(),
                    "model exhausted output token limit without producing text or tool calls (increase --max-output-tokens or lower reasoning_effort)".into(),
                    false,
                )
            } else {
                (
                    "empty_response".into(),
                    format!(
                        "provider returned empty response (finish_reason={finish_reason}) with neither text nor tool calls"
                    ),
                    true,
                )
            };
            return Err(Box::new(SingleAttemptFailure {
                code,
                message,
                retryable,
                timed_out: false,
                output_truncated_empty: is_length,
                interrupted: None,
                provider_stderr,
                partial_text: self.turn.text,
                partial_reasoning: self.turn.reasoning,
                last_delta_ts: self.last_delta_ts,
                usage: self.turn.usage,
                elapsed_ms: started.elapsed().as_millis() as u64,
            }));
        }

        Ok(self.turn.into_result())
    }
}

#[allow(clippy::too_many_arguments)]
fn run_coprocess_attempt(
    pool: &mut ProviderPool,
    bin_path: &Path,
    provider_cfg: &ProviderConfig,
    model: &str,
    api_key: &str,
    session_id: &str,
    stream: &IrStream,
    cwd: &Path,
    stderr_mode: StderrMode,
    stream_to_stderr: bool,
    text_stream_mode: TextStreamMode,
    signals: &SignalState,
    stderr_tracker: &StderrTracker,
    tracer: &mut Tracer,
) -> Result<ProviderTurnResult, Box<SingleAttemptFailure>> {
    let started = Instant::now();
    let pool_key = (
        provider_cfg.name.clone(),
        bin_path.to_path_buf(),
        provider_cfg.args.clone(),
        provider_cfg.base_url.clone(),
    );

    let req_id = pool.alloc_request_id();
    let envelope =
        ProviderRequestEnvelope::from_stream(stream, req_id, model, provider_cfg.timeout_sec)
            .with_session_id(session_id);
    let mut req_line = serde_json::to_string(&envelope).map_err(|e| {
        Box::new(SingleAttemptFailure {
            code: "serialize_error".into(),
            message: format!("failed to serialize coprocess request: {e}"),
            retryable: false,
            timed_out: false,
            output_truncated_empty: false,
            interrupted: None,
            provider_stderr: String::new(),
            partial_text: String::new(),
            partial_reasoning: String::new(),
            last_delta_ts: None,
            usage: None,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    })?;
    req_line.push('\n');

    // Obtain existing live coprocess or spawn a fresh one; if writing fails on a stale pipe,
    // respawn cleanly once (v1.1 §9.2 crash recovery).
    let spawn_err = |err: io::Error| {
        Box::new(SingleAttemptFailure {
            code: "spawn_error".into(),
            message: format!("failed to execute `{}`: {err}", bin_path.display()),
            retryable: false,
            timed_out: false,
            output_truncated_empty: false,
            interrupted: None,
            provider_stderr: String::new(),
            partial_text: String::new(),
            partial_reasoning: String::new(),
            last_delta_ts: None,
            usage: None,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    };
    let mut handle = match pool.coprocesses.remove(&pool_key) {
        Some(mut h) => {
            if h.is_alive() {
                h.clear_stderr();
                h
            } else {
                h.terminate_now();
                CoprocessHandle::spawn(bin_path, provider_cfg, model, api_key, session_id, cwd)
                    .map_err(spawn_err)?
            }
        }
        None => CoprocessHandle::spawn(bin_path, provider_cfg, model, api_key, session_id, cwd)
            .map_err(spawn_err)?,
    };

    let write_ok = handle.stdin.as_mut().is_some_and(|s| {
        s.write_all(req_line.as_bytes())
            .and_then(|_| s.flush())
            .is_ok()
    });
    if !write_ok {
        handle.terminate_now();
        handle = CoprocessHandle::spawn(bin_path, provider_cfg, model, api_key, session_id, cwd)
            .map_err(|err| {
                Box::new(SingleAttemptFailure {
                    code: "spawn_error".into(),
                    message: format!("failed to respawn `{}`: {err}", bin_path.display()),
                    retryable: false,
                    timed_out: false,
                    output_truncated_empty: false,
                    interrupted: None,
                    provider_stderr: String::new(),
                    partial_text: String::new(),
                    partial_reasoning: String::new(),
                    last_delta_ts: None,
                    usage: None,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                })
            })?;
        let retry_write = handle
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::other("coprocess stdin missing"))
            .and_then(|s| s.write_all(req_line.as_bytes()).and_then(|_| s.flush()));
        if let Err(err) = retry_write {
            let stderr = handle.take_stderr_snapshot();
            handle.terminate_now();
            return Err(Box::new(SingleAttemptFailure {
                code: "stdin_write_error".into(),
                message: format!("failed to write coprocess request: {err}"),
                retryable: true,
                timed_out: false,
                output_truncated_empty: false,
                interrupted: None,
                provider_stderr: stderr,
                partial_text: String::new(),
                partial_reasoning: String::new(),
                last_delta_ts: None,
                usage: None,
                elapsed_ms: started.elapsed().as_millis() as u64,
            }));
        }
    }

    signals.set_active_child(handle.child.group_id());

    let idle_timeout = Duration::from_secs(provider_cfg.timeout_sec.max(1));
    let mut idle_deadline = started + idle_timeout + CORE_IDLE_GRACE;
    let mut acc = TurnAccumulator::new(stderr_mode, stream_to_stderr, text_stream_mode);
    let mut timed_out = false;
    let mut interrupted: Option<ExitCode> = None;
    let mut unexpected_eof = false;
    let mut read_io_err: Option<String> = None;

    loop {
        if let Some(code) = signals.termination_exit_code() {
            interrupted = Some(code);
            break;
        }
        match handle.stdout.read_line_until(
            idle_deadline,
            signals.wakeup_handle(),
            || signals.termination_exit_code().is_some(),
            || signals.drain_wakeup(),
        ) {
            Ok(ReadLineOutcome::Line(line)) => {
                match acc.consume_line(&line, stderr_tracker, tracer) {
                    ConsumeOutcome::Ignored => {}
                    ConsumeOutcome::Activity => {
                        idle_deadline = Instant::now() + idle_timeout + CORE_IDLE_GRACE;
                    }
                    ConsumeOutcome::Terminal => break,
                }
            }
            Ok(ReadLineOutcome::Eof) => {
                unexpected_eof = true;
                break;
            }
            Ok(ReadLineOutcome::TimedOut) => {
                timed_out = true;
                break;
            }
            Ok(ReadLineOutcome::SignalWakeup) => {
                if let Some(code) = signals.termination_exit_code() {
                    interrupted = Some(code);
                    break;
                }
            }
            Err(err) => {
                read_io_err = Some(err.to_string());
                break;
            }
        }
    }

    acc.finish_stderr_stream(stderr_tracker);
    signals.clear_active_child();
    let elapsed_ms = started.elapsed().as_millis() as u64;

    if interrupted.is_some() {
        handle.terminate_now();
        return Err(Box::new(SingleAttemptFailure {
            code: "interrupted".into(),
            message: "interrupted by signal".into(),
            retryable: false,
            timed_out: false,
            output_truncated_empty: false,
            interrupted,
            provider_stderr: String::new(),
            partial_text: acc.turn.text,
            partial_reasoning: acc.turn.reasoning,
            last_delta_ts: acc.last_delta_ts,
            usage: acc.turn.usage,
            elapsed_ms,
        }));
    }

    if timed_out {
        let provider_stderr = handle.take_stderr_snapshot();
        handle.terminate_now();
        return Err(Box::new(SingleAttemptFailure {
            code: "timeout".into(),
            message: format!(
                "provider idle timeout after {}s without streaming progress",
                provider_cfg.timeout_sec
            ),
            retryable: false,
            timed_out: true,
            output_truncated_empty: false,
            interrupted: None,
            provider_stderr,
            partial_text: acc.turn.text,
            partial_reasoning: acc.turn.reasoning,
            last_delta_ts: acc.last_delta_ts,
            usage: acc.turn.usage,
            elapsed_ms,
        }));
    }

    let provider_stderr = handle.take_stderr_snapshot();

    // If transport broke or coprocess exited unexpectedly, evict & terminate it cleanly.
    if unexpected_eof || read_io_err.is_some() || !handle.is_alive() {
        let child_exit = handle
            .child
            .try_wait()
            .ok()
            .flatten()
            .and_then(|s| s.code());
        handle.terminate_now();
        if let Some((code, message, retryable)) = acc.turn.last_error {
            let is_timeout =
                code == "timeout" || child_exit == Some(ExitCode::TimeoutOrBudget.as_i32());
            return Err(Box::new(SingleAttemptFailure {
                code,
                message,
                retryable,
                timed_out: is_timeout && !retryable,
                output_truncated_empty: false,
                interrupted: None,
                provider_stderr,
                partial_text: acc.turn.text,
                partial_reasoning: acc.turn.reasoning,
                last_delta_ts: acc.last_delta_ts,
                usage: acc.turn.usage,
                elapsed_ms,
            }));
        }
        if acc.turn.finish_reason.is_some() {
            return acc.finalize_ok(started, provider_stderr);
        }
        let (code, message) = if let Some(err) = read_io_err {
            ("stdout_read_error".into(), err)
        } else if let Some(ec) = child_exit
            && ec != 0
        {
            (
                "provider_exit_nonzero".into(),
                format!("provider coprocess exited with status {ec}"),
            )
        } else {
            (
                "missing_done_event".into(),
                "provider coprocess closed stdout without emitting `done` or `error`".into(),
            )
        };
        return Err(Box::new(SingleAttemptFailure {
            code,
            message,
            retryable: true,
            timed_out: false,
            output_truncated_empty: false,
            interrupted: None,
            provider_stderr,
            partial_text: acc.turn.text,
            partial_reasoning: acc.turn.reasoning,
            last_delta_ts: acc.last_delta_ts,
            usage: acc.turn.usage,
            elapsed_ms,
        }));
    }

    // Coprocess is healthy and idle awaiting the next request — return it to the pool!
    pool.coprocesses.insert(pool_key, handle);

    if let Some((code, message, retryable)) = acc.turn.last_error {
        let is_timeout = code == "timeout";
        return Err(Box::new(SingleAttemptFailure {
            code,
            message,
            retryable,
            timed_out: is_timeout && !retryable,
            output_truncated_empty: false,
            interrupted: None,
            provider_stderr,
            partial_text: acc.turn.text,
            partial_reasoning: acc.turn.reasoning,
            last_delta_ts: acc.last_delta_ts,
            usage: acc.turn.usage,
            elapsed_ms,
        }));
    }

    acc.finalize_ok(started, provider_stderr)
}

#[allow(clippy::too_many_arguments)]
fn run_oneshot_attempt(
    bin_path: &Path,
    provider_cfg: &ProviderConfig,
    model: &str,
    api_key: &str,
    session_id: &str,
    ir_jsonl: &str,
    cwd: &Path,
    stderr_mode: StderrMode,
    stream_to_stderr: bool,
    text_stream_mode: TextStreamMode,
    signals: &SignalState,
    stderr_tracker: &StderrTracker,
    tracer: &mut Tracer,
) -> Result<ProviderTurnResult, Box<SingleAttemptFailure>> {
    let started = Instant::now();

    let mut cmd = Command::new(bin_path);
    cmd.args(&provider_cfg.args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("ANIX_PROVIDER_BASE_URL", &provider_cfg.base_url)
        .env("ANIX_PROVIDER_API_KEY", api_key)
        .env(
            "ANIX_PROVIDER_TIMEOUT_SEC",
            provider_cfg.timeout_sec.to_string(),
        )
        .env("ANIX_MODEL", model)
        .env("ANIX_PROVIDER_MODE", ProviderMode::Oneshot.as_str())
        .env("ANIX_SESSION_ID", session_id);

    let mut child = match platform::spawn_isolated_child(&mut cmd, None) {
        Ok(c) => c,
        Err(err) => {
            return Err(Box::new(SingleAttemptFailure {
                code: "spawn_error".into(),
                message: format!("failed to execute `{}`: {err}", bin_path.display()),
                retryable: false,
                timed_out: false,
                output_truncated_empty: false,
                interrupted: None,
                provider_stderr: String::new(),
                partial_text: String::new(),
                partial_reasoning: String::new(),
                last_delta_ts: None,
                usage: None,
                elapsed_ms: started.elapsed().as_millis() as u64,
            }));
        }
    };

    signals.set_active_child(child.group_id());

    if let Some(mut stdin) = child.take_stdin() {
        let payload = ir_jsonl.as_bytes().to_vec();
        thread::spawn(move || {
            let _ = stdin.write_all(&payload);
        });
    }

    let Some(stdout_pipe) = child.take_stdout() else {
        let _ = signals.terminate_active_child_and_wait(&mut child);
        signals.clear_active_child();
        return Err(Box::new(SingleAttemptFailure {
            code: "stdout_missing".into(),
            message: "provider stdout pipe missing".into(),
            retryable: false,
            timed_out: false,
            output_truncated_empty: false,
            interrupted: None,
            provider_stderr: String::new(),
            partial_text: String::new(),
            partial_reasoning: String::new(),
            last_delta_ts: None,
            usage: None,
            elapsed_ms: started.elapsed().as_millis() as u64,
        }));
    };
    let stderr_pipe = child.take_stderr();
    let stderr_handle = thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut p) = stderr_pipe {
            let _ = p.read_to_string(&mut s);
        }
        s
    });

    let mut reader = InterruptibleLineReader::new(stdout_pipe);
    let idle_timeout = Duration::from_secs(provider_cfg.timeout_sec.max(1));
    let mut idle_deadline = started + idle_timeout + CORE_IDLE_GRACE;
    let mut acc = TurnAccumulator::new(stderr_mode, stream_to_stderr, text_stream_mode);
    let mut timed_out = false;
    let mut interrupted: Option<ExitCode> = None;
    let mut status_override: Option<io::Result<std::process::ExitStatus>> = None;

    loop {
        if let Some(code) = signals.termination_exit_code() {
            interrupted = Some(code);
            status_override = Some(signals.terminate_active_child_and_wait(&mut child));
            break;
        }
        match reader.read_line_until(
            idle_deadline,
            signals.wakeup_handle(),
            || signals.termination_exit_code().is_some(),
            || signals.drain_wakeup(),
        ) {
            Ok(ReadLineOutcome::Line(line)) => {
                if acc.consume_line(&line, stderr_tracker, tracer) != ConsumeOutcome::Ignored {
                    idle_deadline = Instant::now() + idle_timeout + CORE_IDLE_GRACE;
                }
            }
            Ok(ReadLineOutcome::Eof) => break,
            Ok(ReadLineOutcome::TimedOut) => {
                timed_out = true;
                status_override = Some(signals.terminate_active_child_and_wait(&mut child));
                break;
            }
            Ok(ReadLineOutcome::SignalWakeup) => {
                if let Some(code) = signals.termination_exit_code() {
                    interrupted = Some(code);
                    status_override = Some(signals.terminate_active_child_and_wait(&mut child));
                    break;
                }
            }
            Err(err) => {
                acc.turn.last_error = Some(("stdout_read_error".into(), err.to_string(), true));
                break;
            }
        }
    }

    acc.finish_stderr_stream(stderr_tracker);

    let reap_deadline = Instant::now() + COPROCESS_SHUTDOWN_GRACE;
    let status = match status_override {
        Some(st) => st,
        None => loop {
            if let Some(code) = signals.termination_exit_code() {
                interrupted = Some(code);
                break signals.terminate_active_child_and_wait(&mut child);
            }
            match child.wait_until(Some(reap_deadline), Some(signals.wakeup_handle())) {
                Ok(ChildWaitOutcome::Exited(st)) => break Ok(st),
                Ok(ChildWaitOutcome::SignalWakeup) => {
                    signals.drain_wakeup();
                    continue;
                }
                Ok(ChildWaitOutcome::TimedOut) => {
                    timed_out = true;
                    break signals.terminate_active_child_and_wait(&mut child);
                }
                Err(err) => break Err(err),
            }
        },
    };
    signals.clear_active_child();
    let elapsed_ms = started.elapsed().as_millis() as u64;

    if interrupted.is_some() {
        return Err(Box::new(SingleAttemptFailure {
            code: "interrupted".into(),
            message: "interrupted by signal".into(),
            retryable: false,
            timed_out: false,
            output_truncated_empty: false,
            interrupted,
            provider_stderr: String::new(),
            partial_text: acc.turn.text,
            partial_reasoning: acc.turn.reasoning,
            last_delta_ts: acc.last_delta_ts,
            usage: acc.turn.usage,
            elapsed_ms,
        }));
    }

    if timed_out {
        return Err(Box::new(SingleAttemptFailure {
            code: "timeout".into(),
            message: format!(
                "provider idle timeout after {}s without streaming progress",
                provider_cfg.timeout_sec
            ),
            retryable: false,
            timed_out: true,
            output_truncated_empty: false,
            interrupted: None,
            provider_stderr: String::new(),
            partial_text: acc.turn.text,
            partial_reasoning: acc.turn.reasoning,
            last_delta_ts: acc.last_delta_ts,
            usage: acc.turn.usage,
            elapsed_ms,
        }));
    }

    let provider_stderr = stderr_handle.join().unwrap_or_default();
    let child_exit_code = status.ok().and_then(|s| s.code()).unwrap_or(1);
    if child_exit_code == ExitCode::TimeoutOrBudget.as_i32() {
        let (code, message, retryable) = acc.turn.last_error.unwrap_or_else(|| {
            (
                "timeout".into(),
                format!("provider timed out after {}s", provider_cfg.timeout_sec),
                false,
            )
        });
        return Err(Box::new(SingleAttemptFailure {
            code,
            message,
            retryable,
            timed_out: !retryable,
            output_truncated_empty: false,
            interrupted: None,
            provider_stderr,
            partial_text: acc.turn.text,
            partial_reasoning: acc.turn.reasoning,
            last_delta_ts: acc.last_delta_ts,
            usage: acc.turn.usage,
            elapsed_ms,
        }));
    }

    if child_exit_code != 0 || acc.turn.finish_reason.is_none() {
        let (code, message, retryable) = acc.turn.last_error.unwrap_or_else(|| {
            if child_exit_code != 0 {
                (
                    "provider_exit_nonzero".into(),
                    format!("provider exited with status {child_exit_code}"),
                    false,
                )
            } else {
                (
                    "missing_done_event".into(),
                    "provider closed stdout without emitting a `done` event".into(),
                    true,
                )
            }
        });
        return Err(Box::new(SingleAttemptFailure {
            code,
            message,
            retryable,
            timed_out: false,
            output_truncated_empty: false,
            interrupted: None,
            provider_stderr,
            partial_text: acc.turn.text,
            partial_reasoning: acc.turn.reasoning,
            last_delta_ts: acc.last_delta_ts,
            usage: acc.turn.usage,
            elapsed_ms,
        }));
    }

    acc.finalize_ok(started, provider_stderr)
}
