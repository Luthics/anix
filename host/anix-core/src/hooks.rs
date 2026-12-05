//! Built-in `00-posix-runtime` contract hook and optional `pre-context.d/`, `pre-tool.d/`,
//! and `post-tool.d/` external hook runners protected by POSIX `StrictModes` (RFC §§4.4, 7.2 & 8.3).

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anix_proto::exit_code::ExitCode;
use anix_proto::ir::{IrMessage, IrStream, OutputMode, StderrMode};
use serde_json::json;
use thiserror::Error;

use crate::strict_modes::{self, StrictModeError};

const DEFAULT_TOOL_HOOK_TIMEOUT_SEC: u64 = 10;
const POST_TOOL_OUTPUT_STDIN_CAP: usize = 32 * 1024;

#[derive(Debug, Error)]
pub enum HookError {
    #[error(transparent)]
    StrictMode(#[from] StrictModeError),
    #[error("hook `{hook}` failed (exit {code}): {stderr}")]
    Failed {
        hook: String,
        code: i32,
        stderr: String,
    },
    #[error("hook `{hook}` produced invalid output: {reason}")]
    InvalidOutput { hook: String, reason: String },
    #[error("hook `{hook}` I/O error: {source}")]
    Io {
        hook: String,
        #[source]
        source: io::Error,
    },
}

impl HookError {
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::StrictMode(e) => e.exit_code(),
            _ => ExitCode::RuntimeError,
        }
    }
}

#[derive(Debug, Clone)]
enum HookEntry {
    BuiltinPosixRuntime,
    External { path: PathBuf, dir: PathBuf },
    Masked,
}

/// Execute merged `pre-context.d/` pipeline (built-in `00-posix-runtime` + external scripts
/// under `hooks_dir/pre-context.d/`) on a Canonical IR v1 JSONL stream.
#[allow(clippy::too_many_arguments)]
pub fn run_pre_context(
    mut stream: IrStream,
    hooks_dir: &Path,
    cwd: &Path,
    output_mode: OutputMode,
    shell_enabled: bool,
    stderr_mode: StderrMode,
    tool_name: &str,
    has_inbox: bool,
) -> Result<IrStream, HookError> {
    let entries = collect_pre_context_hooks(hooks_dir);

    for (name, entry) in entries {
        match entry {
            HookEntry::Masked => continue,
            HookEntry::BuiltinPosixRuntime => {
                apply_builtin_posix_runtime(
                    &mut stream,
                    output_mode,
                    shell_enabled,
                    stderr_mode,
                    tool_name,
                    has_inbox,
                );
            }
            HookEntry::External { path, dir } => {
                strict_modes::verify_dir(&dir)?;
                strict_modes::verify_file(&path)?;
                let input = stream.to_jsonl().map_err(|e| HookError::InvalidOutput {
                    hook: name.clone(),
                    reason: e.to_string(),
                })?;
                let stdout = run_external_hook(&name, &path, &input, cwd)?;
                stream = IrStream::from_jsonl(&stdout).map_err(|e| HookError::InvalidOutput {
                    hook: name.clone(),
                    reason: e.to_string(),
                })?;
            }
        }
    }

    Ok(stream)
}

fn collect_pre_context_hooks(hooks_dir: &Path) -> BTreeMap<String, HookEntry> {
    let mut map: BTreeMap<String, HookEntry> = BTreeMap::new();
    map.insert("00-posix-runtime".into(), HookEntry::BuiltinPosixRuntime);

    let pre_dir = hooks_dir.join("pre-context.d");
    let Ok(read_dir) = fs::read_dir(&pre_dir) else {
        return map;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if strict_modes::is_hook_mask(&path) {
            map.insert(name, HookEntry::Masked);
        } else if anix_os::is_executable_file(&path) {
            map.insert(
                name,
                HookEntry::External {
                    path,
                    dir: pre_dir.clone(),
                },
            );
        }
    }

    map
}

/// Built-in `00-posix-runtime`: minimal Layer 1 POSIX I/O contract (RFC §4.4).
fn apply_builtin_posix_runtime(
    stream: &mut IrStream,
    output_mode: OutputMode,
    shell_enabled: bool,
    stderr_mode: StderrMode,
    tool_name: &str,
    has_inbox: bool,
) {
    #[cfg(windows)]
    {
        apply_builtin_windows_runtime(
            stream,
            output_mode,
            shell_enabled,
            stderr_mode,
            tool_name,
            has_inbox,
        );
    }

    #[cfg(not(windows))]
    {
        let inbox_line = if has_inbox && shell_enabled {
            "\n- You are running in persistent `--inbox` mode: `$ANIX_INBOX` points to your Maildir inbox; background jobs or sub-agents can send updates back via `anix send \"$ANIX_INBOX\"`."
        } else {
            ""
        };

        let contract = match (output_mode, shell_enabled, stderr_mode) {
        (OutputMode::Reply, false, _) => "\
<posix_runtime>
You are running inside the Anix POSIX runtime (`output=reply`, `shell=none`, pure-text mode).
- No shell or tools are available.
- Your response text is streamed directly to `stdout` (`fd 1`) as the final deliverable. Output only the deliverable requested by your instructions without extraneous preamble.
</posix_runtime>"
            .to_owned(),
        (OutputMode::Reply, true, StderrMode::Auto) => format!(
            "\
<posix_runtime>
You are running inside the Anix POSIX runtime (`output=reply`, `stderr=auto`, tool=`{tool_name}`).
- Your FINAL text reply (after all `{tool_name}` tool calls finish) is delivered directly to `stdout` (`fd 1`). Intermediate commentary during tool-calling turns goes to `stderr` (`fd 2`).
- `$ANIX_OUT` is NOT mounted in `output=reply` mode; do NOT write to `$ANIX_OUT`.
- You may write progress notes or warnings during shell execution to `$ANIX_ERR` (`fd 2`, write-only pipe: redirect into it, never read it).
- `$ANIX_CTL` is a write-only JSONL side-channel pipe for runtime control frames (e.g. `compact`, `fold`, `media`, `hold`, `release`).{inbox_line}
</posix_runtime>"
        ),
        (OutputMode::Reply, true, StderrMode::Explicit) => format!(
            "\
<posix_runtime>
You are running inside the Anix POSIX runtime (`output=reply`, `stderr=explicit`, tool=`{tool_name}`).
- Your FINAL text reply (after all `{tool_name}` tool calls finish) is delivered directly to `stdout` (`fd 1`). Intermediate text during tool-calling turns is hidden from humans.
- `$ANIX_OUT` is NOT mounted in `output=reply` mode; do NOT write to `$ANIX_OUT`.
- Any progress note or warning intended for humans during shell execution MUST be explicitly written via `{tool_name}` to `$ANIX_ERR` (`fd 2`, write-only pipe: redirect into it, never read it).
- `$ANIX_CTL` is a write-only JSONL side-channel pipe for runtime control frames (e.g. `compact`, `fold`, `media`, `hold`, `release`).{inbox_line}
</posix_runtime>"
        ),
        (OutputMode::Explicit, _, StderrMode::Auto) => format!(
            "\
<posix_runtime>
You are running inside the Anix POSIX runtime (`output=explicit`, `stderr=auto`, tool=`{tool_name}`).
- Your normal text replies are streamed to `stderr` for human observation.
- Final deliverable payload MUST be written via `{tool_name}` to `$ANIX_OUT` (`stdout`, `fd 1`). Never rely on normal prose for structured deliverables.
- You may write progress notes or warnings during shell execution to `$ANIX_ERR` (`fd 2`).
- `$ANIX_OUT`, `$ANIX_ERR`, and `$ANIX_CTL` are write-only anonymous pipes: redirect into them (e.g. `> \"$ANIX_OUT\"`), NEVER read, `cat`, `wc`, `head`, or inspect them.{inbox_line}
</posix_runtime>"
        ),
        (OutputMode::Explicit, _, StderrMode::Explicit) => format!(
            "\
<posix_runtime>
You are running inside the Anix POSIX runtime (`output=explicit`, `stderr=explicit`, tool=`{tool_name}`).
- Your normal text replies are internal thoughts ONLY and are COMPLETELY INVISIBLE to humans (recorded to structured Trace only when enabled).
- Any message, status, or warning intended for humans MUST be explicitly written via `{tool_name}` to `$ANIX_ERR` (`fd 2`).
- Final deliverable payload MUST be written via `{tool_name}` to `$ANIX_OUT` (`stdout`, `fd 1`).
- `$ANIX_OUT`, `$ANIX_ERR`, and `$ANIX_CTL` are write-only anonymous pipes: redirect into them (e.g. `> \"$ANIX_OUT\"`), NEVER read, `cat`, `wc`, `head`, or inspect them.{inbox_line}
</posix_runtime>"
        ),
        (OutputMode::None, false, _) => "\
<posix_runtime>
You are running inside the Anix POSIX runtime (`output=none`, `shell=none`).
- `stdout` (`fd 1`) is disabled (0 bytes); no tools are available.
</posix_runtime>"
            .to_owned(),
        (OutputMode::None, true, StderrMode::Auto) => format!(
            "\
<posix_runtime>
You are running inside the Anix POSIX runtime (`output=none`, `stderr=auto`, tool=`{tool_name}`).
- `stdout` (`fd 1`) is strictly silent and `$ANIX_OUT` is NOT mounted. Deliver results via side effects (e.g. editing files) using `{tool_name}`.
- Your normal text replies and `$ANIX_ERR` writes go to `stderr` (`fd 2`) for human observation (`$ANIX_ERR` is a write-only pipe: redirect into it, never read it).
- `$ANIX_CTL` is a write-only JSONL side-channel pipe for runtime control frames.{inbox_line}
</posix_runtime>"
        ),
        (OutputMode::None, true, StderrMode::Explicit) => format!(
            "\
<posix_runtime>
You are running inside the Anix POSIX runtime (`output=none`, `stderr=explicit`, tool=`{tool_name}`).
- `stdout` (`fd 1`) is strictly silent and `$ANIX_OUT` is NOT mounted. Deliver results via side effects (e.g. editing files) using `{tool_name}`.
- Your normal text replies are invisible to humans; write any human-facing status or warnings explicitly via `{tool_name}` to `$ANIX_ERR` (`fd 2`, write-only pipe: redirect into it, never read it).
- `$ANIX_CTL` is a write-only JSONL side-channel pipe for runtime control frames.{inbox_line}
</posix_runtime>"
        ),
    };

        prepend_to_first_system(stream, &contract);
    }
}

#[cfg(windows)]
fn apply_builtin_windows_runtime(
    stream: &mut IrStream,
    output_mode: OutputMode,
    shell_enabled: bool,
    stderr_mode: StderrMode,
    tool_name: &str,
    has_inbox: bool,
) {
    let inbox_line = if has_inbox && shell_enabled {
        "\n- You are running in persistent `--inbox` mode: `$env:ANIX_INBOX` points to your Maildir inbox; background jobs or sub-agents can send updates back via `anix send $env:ANIX_INBOX`."
    } else {
        ""
    };

    let contract = match (output_mode, shell_enabled, stderr_mode) {
        (OutputMode::Reply, false, _) => "\
<windows_runtime>
You are running inside the Anix Windows runtime (`output=reply`, `shell=none`, pure-text mode).
- No shell or tools are available.
- Your response text is streamed directly to `stdout` as the final deliverable. Output only the deliverable requested by your instructions without extraneous preamble.
</windows_runtime>"
            .to_owned(),
        (OutputMode::Reply, true, StderrMode::Auto) => format!(
            "\
<windows_runtime>
You are running inside the Anix Windows runtime (`output=reply`, `stderr=auto`, tool=`{tool_name}`, PowerShell 7 / `pwsh`).
- Commands passed to `{tool_name}` execute in PowerShell (`pwsh`/`powershell`, UTF-8 no-BOM).
- Your FINAL text reply (after all `{tool_name}` tool calls finish) is delivered directly to `stdout`. Intermediate commentary during tool-calling turns goes to `stderr`.
- `$env:ANIX_OUT` is NOT mounted in `output=reply` mode.
- You may write progress notes or warnings to `$env:ANIX_ERR` (write-only channel; use `Add-Content` or `Set-Content`).
- `$env:ANIX_CTL` is a write-only Named Pipe for runtime control frames via `aview`/`aclr`/`aplan`/`asub`.{inbox_line}
</windows_runtime>"
        ),
        (OutputMode::Reply, true, StderrMode::Explicit) => format!(
            "\
<windows_runtime>
You are running inside the Anix Windows runtime (`output=reply`, `stderr=explicit`, tool=`{tool_name}`, PowerShell 7 / `pwsh`).
- Commands passed to `{tool_name}` execute in PowerShell (`pwsh`/`powershell`, UTF-8 no-BOM).
- Your FINAL text reply is delivered directly to `stdout`. Intermediate text during tool-calling turns is hidden from humans.
- Any progress note or warning intended for humans MUST be explicitly written to `$env:ANIX_ERR`.
- `$env:ANIX_CTL` is a write-only Named Pipe for runtime control frames via `aview`/`aclr`/`aplan`/`asub`.{inbox_line}
</windows_runtime>"
        ),
        (OutputMode::Explicit, _, StderrMode::Auto) => format!(
            "\
<windows_runtime>
You are running inside the Anix Windows runtime (`output=explicit`, `stderr=auto`, tool=`{tool_name}`, PowerShell 7 / `pwsh`).
- Commands passed to `{tool_name}` execute in PowerShell (`pwsh`/`powershell`, UTF-8 no-BOM).
- Normal text replies stream to `stderr`. Final deliverable MUST be written to `$env:ANIX_OUT`.
- `$env:ANIX_OUT` and `$env:ANIX_ERR` are write-only output channels (use `Add-Content` or `Set-Content`), and `$env:ANIX_CTL` is a write-only Named Pipe: write to them, NEVER read them.{inbox_line}
</windows_runtime>"
        ),
        (OutputMode::Explicit, _, StderrMode::Explicit) => format!(
            "\
<windows_runtime>
You are running inside the Anix Windows runtime (`output=explicit`, `stderr=explicit`, tool=`{tool_name}`, PowerShell 7 / `pwsh`).
- Commands passed to `{tool_name}` execute in PowerShell (`pwsh`/`powershell`, UTF-8 no-BOM).
- Normal text replies are internal thoughts ONLY. Write human-facing status to `$env:ANIX_ERR` and final deliverable to `$env:ANIX_OUT`.{inbox_line}
</windows_runtime>"
        ),
        (OutputMode::None, false, _) => "\
<windows_runtime>
You are running inside the Anix Windows runtime (`output=none`, `shell=none`).
- `stdout` is disabled (0 bytes); no tools are available.
</windows_runtime>"
            .to_owned(),
        (OutputMode::None, true, StderrMode::Auto) => format!(
            "\
<windows_runtime>
You are running inside the Anix Windows runtime (`output=none`, `stderr=auto`, tool=`{tool_name}`, PowerShell 7 / `pwsh`).
- Commands passed to `{tool_name}` execute in PowerShell (`pwsh`/`powershell`, UTF-8 no-BOM).
- `stdout` is strictly silent and `$env:ANIX_OUT` is NOT mounted. Deliver results via side effects using `{tool_name}`.
- Normal text replies and `$env:ANIX_ERR` writes go to `stderr` for human observation.{inbox_line}
</windows_runtime>"
        ),
        (OutputMode::None, true, StderrMode::Explicit) => format!(
            "\
<windows_runtime>
You are running inside the Anix Windows runtime (`output=none`, `stderr=explicit`, tool=`{tool_name}`, PowerShell 7 / `pwsh`).
- Commands passed to `{tool_name}` execute in PowerShell (`pwsh`/`powershell`, UTF-8 no-BOM).
- `stdout` is strictly silent and `$env:ANIX_OUT` is NOT mounted. Deliver results via side effects using `{tool_name}`.
- Write any human-facing status or warnings explicitly to `$env:ANIX_ERR`.{inbox_line}
</windows_runtime>"
        ),
    };

    prepend_to_first_system(stream, &contract);
}

fn prepend_to_first_system(stream: &mut IrStream, prefix: &str) {
    if let Some(IrMessage::System { text, .. }) = stream
        .messages
        .iter_mut()
        .find(|m| matches!(m, IrMessage::System { .. }))
    {
        if text.is_empty() {
            *text = prefix.to_owned();
        } else {
            *text = format!("{prefix}\n\n{text}");
        }
    } else {
        stream.messages.insert(0, IrMessage::system(0, prefix));
    }
}

fn run_external_hook(
    name: &str,
    path: &Path,
    stdin_data: &str,
    cwd: &Path,
) -> Result<String, HookError> {
    let mut cmd = Command::new(path);
    cmd.current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|source| HookError::Io {
        hook: name.to_owned(),
        source,
    })?;

    if let Some(mut stdin) = child.stdin.take() {
        let data = stdin_data.as_bytes().to_vec();
        thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
    }

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_handle = thread::spawn(move || {
        let mut s = String::new();
        if let Some(ref mut p) = stdout_pipe {
            let _ = p.read_to_string(&mut s);
        }
        s
    });
    let err_handle = thread::spawn(move || {
        let mut s = String::new();
        if let Some(ref mut p) = stderr_pipe {
            let _ = p.read_to_string(&mut s);
        }
        s
    });

    let status = child.wait().map_err(|source| HookError::Io {
        hook: name.to_owned(),
        source,
    })?;

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();

    if !status.success() {
        return Err(HookError::Failed {
            hook: name.to_owned(),
            code: status.code().unwrap_or(1),
            stderr: stderr.trim().to_owned(),
        });
    }

    Ok(stdout)
}

/// Metadata passed to optional `hooks/pre-tool.d/` executable hooks before shell execution.
#[derive(Debug, Clone, Copy)]
pub struct PreToolHookCtx<'a> {
    pub tool_name: &'a str,
    pub cmd: &'a str,
    pub cwd: &'a Path,
    pub turn_id: u64,
    pub model: &'a str,
    pub provider: &'a str,
    pub session_id: &'a str,
    pub wal_path: Option<&'a Path>,
}

/// Decision returned by `hooks/pre-tool.d/` pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreToolOutcome {
    /// Proceed with shell execution using `cmd` (potentially rewritten by a hook's stdout).
    Allow { cmd: String },
    /// Soft deny (exit `126`): return `reason` as a tool error to the model without aborting `anix`.
    Deny { reason: String },
    /// Fail-Closed abort (exit `75`, other non-zero, or timeout): halt turn with `EX_TEMPFAIL`.
    Abort { reason: String },
}

/// Metadata passed to optional `hooks/post-tool.d/` executable hooks after shell execution.
#[derive(Debug, Clone, Copy)]
pub struct PostToolHookCtx<'a> {
    pub tool_name: &'a str,
    pub cmd: &'a str,
    pub exit_code: i32,
    pub output: &'a str,
    pub cwd: &'a Path,
    pub turn_id: u64,
    pub model: &'a str,
    pub provider: &'a str,
    pub session_id: &'a str,
    pub wal_path: Option<&'a Path>,
}

/// Collected Fail-Open feedback and warnings from `hooks/post-tool.d/`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PostToolOutcome {
    pub feedback: Vec<(String, String)>,
    pub warnings: Vec<String>,
}

/// Execute optional `hooks/pre-tool.d/` hooks in ASCII lexical order.
///
/// Zero forks / zero overhead when `pre-tool.d/` does not exist or has no active hooks.
pub fn run_pre_tool(
    hooks_dir: &Path,
    ctx: &PreToolHookCtx<'_>,
) -> Result<PreToolOutcome, HookError> {
    let dir = hooks_dir.join("pre-tool.d");
    let entries = collect_executable_hooks(&dir);
    if entries.is_empty() {
        return Ok(PreToolOutcome::Allow {
            cmd: ctx.cmd.to_owned(),
        });
    }
    strict_modes::verify_dir(&dir)?;

    let timeout = resolve_tool_hook_timeout();
    let mut cur_cmd = ctx.cmd.to_owned();
    let turn_str = ctx.turn_id.to_string();
    let cwd_str = ctx.cwd.display().to_string();
    let wal_str = ctx.wal_path.map(|p| p.display().to_string());

    for (name, path) in entries {
        strict_modes::verify_file(&path)?;
        let payload = json!({
            "event": "pre_tool",
            "tool": ctx.tool_name,
            "cmd": cur_cmd,
            "cwd": cwd_str,
            "turn_id": ctx.turn_id,
            "model": ctx.model,
            "provider": ctx.provider,
            "session_id": ctx.session_id,
        });
        let stdin_line = format!("{payload}\n");
        let mut envs: Vec<(&str, &str)> = vec![
            ("ANIX_HOOK_EVENT", "pre_tool"),
            ("ANIX_TOOL_NAME", ctx.tool_name),
            ("ANIX_TOOL_CMD", &cur_cmd),
            ("ANIX_TURN_ID", &turn_str),
            ("ANIX_MODEL", ctx.model),
            ("ANIX_PROVIDER", ctx.provider),
            ("ANIX_CWD", &cwd_str),
            ("ANIX_SESSION_ID", ctx.session_id),
        ];
        if let Some(ref w) = wal_str {
            envs.push(("ANIX_WAL", w));
        }

        match run_hook_with_timeout(&name, &path, &stdin_line, ctx.cwd, &envs, timeout)? {
            HookExecResult::TimedOut => {
                return Ok(PreToolOutcome::Abort {
                    reason: format!(
                        "pre-tool hook `{name}` timed out after {}s",
                        timeout.as_secs()
                    ),
                });
            }
            HookExecResult::Exited {
                code: 0, stdout, ..
            } => {
                let rewritten = stdout.trim_end_matches(['\r', '\n']);
                if !rewritten.trim().is_empty() {
                    cur_cmd = rewritten.to_owned();
                }
            }
            HookExecResult::Exited {
                code: 126,
                stdout,
                stderr,
            } => {
                let msg = first_nonempty(&[stdout.trim(), stderr.trim()])
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("Denied by pre-tool hook `{name}`"));
                return Ok(PreToolOutcome::Deny { reason: msg });
            }
            HookExecResult::Exited {
                code,
                stdout,
                stderr,
            } => {
                let detail = first_nonempty(&[stderr.trim(), stdout.trim()])
                    .map(|d| format!("pre-tool hook `{name}` failed (exit {code}): {d}"))
                    .unwrap_or_else(|| format!("pre-tool hook `{name}` aborted with exit {code}"));
                return Ok(PreToolOutcome::Abort { reason: detail });
            }
        }
    }

    Ok(PreToolOutcome::Allow { cmd: cur_cmd })
}

/// Execute optional `hooks/post-tool.d/` hooks in ASCII lexical order (Fail-Open except StrictModes).
///
/// Zero forks / zero overhead when `post-tool.d/` does not exist or has no active hooks.
pub fn run_post_tool(
    hooks_dir: &Path,
    ctx: &PostToolHookCtx<'_>,
) -> Result<PostToolOutcome, HookError> {
    let dir = hooks_dir.join("post-tool.d");
    let entries = collect_executable_hooks(&dir);
    if entries.is_empty() {
        return Ok(PostToolOutcome::default());
    }
    strict_modes::verify_dir(&dir)?;

    let timeout = resolve_tool_hook_timeout();
    let turn_str = ctx.turn_id.to_string();
    let exit_str = ctx.exit_code.to_string();
    let cwd_str = ctx.cwd.display().to_string();
    let wal_str = ctx.wal_path.map(|p| p.display().to_string());
    let output_slice = truncate_utf8_bytes(ctx.output, POST_TOOL_OUTPUT_STDIN_CAP);

    let payload = json!({
        "event": "post_tool",
        "tool": ctx.tool_name,
        "cmd": ctx.cmd,
        "exit_code": ctx.exit_code,
        "output": output_slice,
        "cwd": cwd_str,
        "turn_id": ctx.turn_id,
        "model": ctx.model,
        "provider": ctx.provider,
        "session_id": ctx.session_id,
    });
    let stdin_line = format!("{payload}\n");

    let mut envs: Vec<(&str, &str)> = vec![
        ("ANIX_HOOK_EVENT", "post_tool"),
        ("ANIX_TOOL_NAME", ctx.tool_name),
        ("ANIX_TOOL_CMD", ctx.cmd),
        ("ANIX_TOOL_EXIT", &exit_str),
        ("ANIX_TURN_ID", &turn_str),
        ("ANIX_MODEL", ctx.model),
        ("ANIX_PROVIDER", ctx.provider),
        ("ANIX_CWD", &cwd_str),
        ("ANIX_SESSION_ID", ctx.session_id),
    ];
    if let Some(ref w) = wal_str {
        envs.push(("ANIX_WAL", w));
    }

    let mut outcome = PostToolOutcome::default();
    for (name, path) in entries {
        strict_modes::verify_file(&path)?;
        match run_hook_with_timeout(&name, &path, &stdin_line, ctx.cwd, &envs, timeout) {
            Ok(HookExecResult::Exited {
                code: 0, stdout, ..
            }) => {
                let fb = stdout.trim();
                if !fb.is_empty() {
                    outcome.feedback.push((name, fb.to_owned()));
                }
            }
            Ok(HookExecResult::Exited {
                code,
                stdout,
                stderr,
            }) => {
                let detail = first_nonempty(&[stderr.trim(), stdout.trim()]).unwrap_or("");
                let msg = if detail.is_empty() {
                    format!("post-tool hook `{name}` exited with code {code} (ignored)")
                } else {
                    format!("post-tool hook `{name}` exited {code}: {detail}")
                };
                outcome.warnings.push(msg);
            }
            Ok(HookExecResult::TimedOut) => {
                outcome.warnings.push(format!(
                    "post-tool hook `{name}` timed out after {}s (ignored)",
                    timeout.as_secs()
                ));
            }
            Err(err) => {
                outcome
                    .warnings
                    .push(format!("post-tool hook `{name}` error: {err}"));
            }
        }
    }

    Ok(outcome)
}

fn collect_executable_hooks(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut map: BTreeMap<String, PathBuf> = BTreeMap::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if strict_modes::is_hook_mask(&path) {
            continue;
        }
        if anix_os::is_executable_file(&path) {
            map.insert(name, path);
        }
    }
    map.into_iter().collect()
}

fn resolve_tool_hook_timeout() -> Duration {
    let secs = env::var("ANIX_HOOK_TIMEOUT_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|s| s.clamp(1, 300))
        .unwrap_or(DEFAULT_TOOL_HOOK_TIMEOUT_SEC);
    Duration::from_secs(secs)
}

enum HookExecResult {
    Exited {
        code: i32,
        stdout: String,
        stderr: String,
    },
    TimedOut,
}

fn run_hook_with_timeout(
    name: &str,
    path: &Path,
    stdin_data: &str,
    cwd: &Path,
    envs: &[(&str, &str)],
    timeout: Duration,
) -> Result<HookExecResult, HookError> {
    let mut cmd = Command::new(path);
    cmd.current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for &(k, v) in envs {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().map_err(|source| HookError::Io {
        hook: name.to_owned(),
        source,
    })?;

    if let Some(mut stdin) = child.stdin.take() {
        let data = stdin_data.as_bytes().to_vec();
        thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
    }

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_handle = thread::spawn(move || {
        let mut s = String::new();
        if let Some(ref mut p) = stdout_pipe {
            let _ = p.read_to_string(&mut s);
        }
        s
    });
    let err_handle = thread::spawn(move || {
        let mut s = String::new();
        if let Some(ref mut p) = stderr_pipe {
            let _ = p.read_to_string(&mut s);
        }
        s
    });

    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = out_handle.join().unwrap_or_default();
                let stderr = err_handle.join().unwrap_or_default();
                return Ok(HookExecResult::Exited {
                    code: status.code().unwrap_or(1),
                    stdout,
                    stderr,
                });
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Ok(HookExecResult::TimedOut);
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(source) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(HookError::Io {
                    hook: name.to_owned(),
                    source,
                });
            }
        }
    }
}

fn first_nonempty<'a>(candidates: &[&'a str]) -> Option<&'a str> {
    candidates.iter().copied().find(|s| !s.is_empty())
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}
