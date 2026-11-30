//! `asub`: ergonomic POSIX sub-agent launcher (`anix-tools` Layer 2).
//!
//! Launches a clean child `anix` agent in one command — inheriting parent agent/config/model/approval
//! boundary automatically, supporting optional `--fork` (self-fork active WAL with auto-cleanup),
//! `--async` (detached background execution with `Hold` lease + `--notify "$ANIX_INBOX"`), and
//! streaming live lifecycle updates over `$ANIX_CTL` (`CtlFrame::Subagent`) for TUI visibility.

use std::env;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode as StdExitCode, Stdio};

use anix_proto::ctl::{CtlFrame, SubagentStatus};
use anix_proto::exit_code::ExitCode;
use anix_tools::send_ctl_frame;
use uuid::Uuid;

const DEFAULT_ASYNC_TIMEOUT_SEC: u64 = 600;
const MAX_TASK_PREVIEW_CHARS: usize = 80;

const USAGE: &str = "\
Usage:
  asub [OPTIONS] <PROMPT...>
  <stdin> | asub [OPTIONS] [PROMPT...]

Options:
  --fork                    Fork active parent WAL (`$ANIX_WAL` @ `$ANIX_LEAF`) into an isolated child branch
  --async                   Run detached in background, register a hold lease, and notify `$ANIX_INBOX` on exit
  -a, --agent <NAME|PATH>   Agent script path or name under `~/.config/anix/agents/` (defaults to `$ANIX_AGENT`)
  -m, --model <PROV/MODEL>  Override model (`provider/model` or bare model; defaults to `$ANIX_SELF_MODEL`)
  -p, --provider <NAME>     Override provider name explicitly
  --config <FILE>           Explicit `config.toml` (defaults to `$ANIX_SELF_CONFIG`)
  --shell <SPEC>            Override shell (`none` for pure-text; cannot bypass parent `approve-wrap`)
  --cwd <DIR>               Working directory for the sub-agent
  --keep-wal <PATH>         Persist forked WAL at `<PATH>` instead of auto-cleaning temp WAL
  --id <NAME>               Custom sub-agent identifier (default: `sub-<4hex>`)
  --timeout <SEC>           Hold lease deadline in seconds for `--async` (default: 600)
  -h, --help                Show help
  -V, --version             Show version";

#[derive(Debug, Default, PartialEq, Eq)]
struct CliOpts {
    fork: bool,
    is_async: bool,
    agent: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    config: Option<PathBuf>,
    shell: Option<String>,
    cwd: Option<PathBuf>,
    keep_wal: Option<PathBuf>,
    id: Option<String>,
    timeout_sec: u64,
    prompt: String,
}

fn parse_args(args: &[String]) -> Result<Option<CliOpts>, String> {
    let mut opts = CliOpts {
        timeout_sec: DEFAULT_ASYNC_TIMEOUT_SEC,
        ..Default::default()
    };
    let mut prompt_parts: Vec<String> = Vec::new();
    let mut i = 0usize;
    let mut positional_only = false;

    while i < args.len() {
        let a = &args[i];
        if !positional_only {
            match a.as_str() {
                "-h" | "--help" => {
                    println!("{USAGE}");
                    return Ok(None);
                }
                "-V" | "--version" => {
                    println!("asub {}", env!("CARGO_PKG_VERSION"));
                    return Ok(None);
                }
                "--" => {
                    positional_only = true;
                    i += 1;
                    continue;
                }
                "--fork" => {
                    opts.fork = true;
                    i += 1;
                    continue;
                }
                "--async" => {
                    opts.is_async = true;
                    i += 1;
                    continue;
                }
                "-a" | "--agent" => {
                    let val = args.get(i + 1).ok_or("missing value for --agent")?;
                    opts.agent = Some(val.clone());
                    i += 2;
                    continue;
                }
                "-m" | "--model" => {
                    let val = args.get(i + 1).ok_or("missing value for --model")?;
                    opts.model = Some(val.clone());
                    i += 2;
                    continue;
                }
                "-p" | "--provider" => {
                    let val = args.get(i + 1).ok_or("missing value for --provider")?;
                    opts.provider = Some(val.clone());
                    i += 2;
                    continue;
                }
                "--config" => {
                    let val = args.get(i + 1).ok_or("missing value for --config")?;
                    opts.config = Some(PathBuf::from(val));
                    i += 2;
                    continue;
                }
                "--shell" => {
                    let val = args.get(i + 1).ok_or("missing value for --shell")?;
                    opts.shell = Some(val.clone());
                    i += 2;
                    continue;
                }
                "--cwd" => {
                    let val = args.get(i + 1).ok_or("missing value for --cwd")?;
                    opts.cwd = Some(PathBuf::from(val));
                    i += 2;
                    continue;
                }
                "--keep-wal" => {
                    let val = args.get(i + 1).ok_or("missing value for --keep-wal")?;
                    opts.keep_wal = Some(PathBuf::from(val));
                    i += 2;
                    continue;
                }
                "--id" => {
                    let val = args.get(i + 1).ok_or("missing value for --id")?;
                    let clean = val.trim();
                    if clean.is_empty() {
                        return Err("--id must not be empty".into());
                    }
                    opts.id = Some(clean.to_owned());
                    i += 2;
                    continue;
                }
                "--timeout" => {
                    let val = args.get(i + 1).ok_or("missing value for --timeout")?;
                    let secs = val.trim().parse::<u64>().map_err(|_| {
                        format!("invalid --timeout `{val}` (expected integer >= 1)")
                    })?;
                    if secs == 0 {
                        return Err("--timeout must be >= 1".into());
                    }
                    opts.timeout_sec = secs;
                    i += 2;
                    continue;
                }
                other if other.starts_with('-') => {
                    return Err(format!(
                        "unknown flag `{other}` (use `--` before prompts starting with `-`)"
                    ));
                }
                _ => {}
            }
        }
        prompt_parts.push(a.clone());
        i += 1;
    }

    opts.prompt = prompt_parts.join(" ");
    Ok(Some(opts))
}

fn main() -> StdExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let opts = match parse_args(&args) {
        Ok(Some(o)) => o,
        Ok(None) => return ExitCode::Success.into(),
        Err(msg) => {
            eprintln!("asub: {msg}\n{USAGE}");
            return ExitCode::UsageError.into();
        }
    };

    let stdin_is_tty = unsafe { libc::isatty(libc::STDIN_FILENO) == 1 };
    if opts.prompt.trim().is_empty() && (stdin_is_tty || opts.is_async) {
        eprintln!("asub: missing prompt\n{USAGE}");
        return ExitCode::UsageError.into();
    }

    let sub_id = opts
        .id
        .clone()
        .unwrap_or_else(|| format!("sub-{}", &Uuid::new_v4().simple().to_string()[..4]));

    let anix_bin = match resolve_anix_bin() {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("asub: {msg}");
            return ExitCode::RuntimeError.into();
        }
    };

    let home_dir = env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let cwd = opts
        .cwd
        .clone()
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let agent_path = match resolve_agent_path(opts.agent.as_deref(), &cwd, &home_dir) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("asub: {msg}");
            return ExitCode::UsageError.into();
        }
    };

    let parent_shell = env_non_empty("ANIX_SELF_SHELL");
    let effective_shell =
        match resolve_child_shell(opts.shell.as_deref(), parent_shell.as_deref(), &sub_id) {
            Ok(s) => s,
            Err(msg) => {
                eprintln!("asub: {msg}");
                return ExitCode::UsageError.into();
            }
        };

    let effective_config = opts.config.clone().or_else(|| {
        env_non_empty("ANIX_SELF_CONFIG")
            .map(PathBuf::from)
            .filter(|p| p.is_file())
    });

    let inherited_model = env_non_empty("ANIX_SELF_MODEL");
    let effective_model_display = opts
        .model
        .clone()
        .or_else(|| inherited_model.clone())
        .unwrap_or_else(|| "default".into());

    // Handle optional `--fork` (auto-fork parent's active WAL at `$ANIX_LEAF`).
    let mut temp_wal_to_clean: Option<PathBuf> = None;
    let wal_path: Option<PathBuf> = if opts.fork {
        let Some(parent_wal) = env_non_empty("ANIX_WAL") else {
            eprintln!("asub: --fork requires an active parent WAL (`$ANIX_WAL` is not set)");
            return ExitCode::UsageError.into();
        };
        if !Path::new(&parent_wal).is_file() {
            eprintln!("asub: parent WAL `{parent_wal}` does not exist");
            return ExitCode::RuntimeError.into();
        }
        let dst_wal = match opts.keep_wal.clone() {
            Some(p) => p,
            None => {
                let p = PathBuf::from(format!(
                    "/tmp/anix-{}-{}.wal.jsonl",
                    sanitize_id(&sub_id),
                    &Uuid::new_v4().simple().to_string()[..8]
                ));
                if !opts.is_async {
                    temp_wal_to_clean = Some(p.clone());
                }
                p
            }
        };

        let mut fork_cmd = Command::new(&anix_bin);
        fork_cmd.arg("fork").arg(&parent_wal);
        if let Some(leaf) = env_non_empty("ANIX_LEAF") {
            fork_cmd.args(["--leaf", &leaf]);
        }
        fork_cmd
            .args(["-o", &dst_wal.display().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        match fork_cmd.output() {
            Ok(out) if out.status.success() => Some(dst_wal),
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr);
                eprintln!("asub: `anix fork` failed: {}", err.trim());
                return ExitCode::RuntimeError.into();
            }
            Err(err) => {
                eprintln!("asub: failed invoking `anix fork`: {err}");
                return ExitCode::RuntimeError.into();
            }
        }
    } else {
        None
    };

    let parent_inbox = if opts.is_async {
        match env_non_empty("ANIX_INBOX") {
            Some(dir) => Some(PathBuf::from(dir)),
            None => {
                eprintln!(
                    "asub: --async requires a persistent parent `--inbox` (`$ANIX_INBOX` is not set)"
                );
                return ExitCode::UsageError.into();
            }
        }
    } else {
        None
    };

    let mut cmd = Command::new(&anix_bin);
    cmd.current_dir(&cwd).arg("-q");

    if let Some(ref cfg) = effective_config {
        cmd.args(["--config", &cfg.display().to_string()]);
    }
    if let Some(ref prov) = opts.provider {
        cmd.args(["--provider", prov]);
    }
    if let Some(ref model) = opts.model {
        cmd.args(["--model", model]);
    } else if opts.provider.is_none()
        && let Some(ref inh) = inherited_model
    {
        cmd.args(["--model", inh]);
    }
    if let Some(ref sh) = effective_shell {
        cmd.args(["--shell", sh]);
    }
    if let Some(ref wal) = wal_path {
        cmd.args(["-c", &wal.display().to_string()]);
    }
    if let Some(ref inbox) = parent_inbox {
        cmd.args([
            "--notify",
            &inbox.display().to_string(),
            "--notify-id",
            &sub_id,
        ]);
    }

    cmd.arg(&agent_path);
    if !opts.prompt.trim().is_empty() {
        cmd.arg("--").arg(&opts.prompt);
    }

    let agent_label = agent_path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "agent".into());
    let task_preview = clean_preview(
        if opts.prompt.trim().is_empty() {
            "(stdin)"
        } else {
            &opts.prompt
        },
        MAX_TASK_PREVIEW_CHARS,
    );

    if opts.is_async {
        let log_path = PathBuf::from(format!(
            "/tmp/anix-{}-{}.log",
            sanitize_id(&sub_id),
            &Uuid::new_v4().simple().to_string()[..6]
        ));
        let log_file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&log_path)
        {
            Ok(f) => f,
            Err(err) => {
                eprintln!(
                    "asub: failed creating async log `{}`: {err}",
                    log_path.display()
                );
                return ExitCode::RuntimeError.into();
            }
        };
        let log_err = match log_file.try_clone() {
            Ok(f) => f,
            Err(err) => {
                eprintln!("asub: failed cloning async log fd: {err}");
                return ExitCode::RuntimeError.into();
            }
        };
        cmd.stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err));

        // Detach session & close inherited parent `$ANIX_OUT`/`$ANIX_ERR`/`$ANIX_CTL` FDs (3..=9)
        // so the parent shell command returns immediately without holding pipes open.
        // SAFETY: `pre_exec` invokes only async-signal-safe syscalls (`setsid`, `close`).
        unsafe {
            cmd.pre_exec(|| {
                let _ = libc::setsid();
                for fd in 3..=9 {
                    let _ = libc::close(fd);
                }
                Ok(())
            });
        }

        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                eprintln!("asub: failed spawning async sub-agent: {err}");
                return ExitCode::RuntimeError.into();
            }
        };
        let pid = child.id();

        let _ = send_ctl_frame(&CtlFrame::Hold {
            id: sub_id.clone(),
            deadline_sec: opts.timeout_sec,
            label: Some(format!("sub:{sub_id} {task_preview}")),
        });
        let _ = send_ctl_frame(&CtlFrame::Subagent {
            id: sub_id.clone(),
            status: SubagentStatus::Started,
            pid: Some(pid),
            agent: Some(agent_label),
            model: Some(effective_model_display),
            task: Some(task_preview),
            is_async: true,
            exit_code: None,
        });

        println!(
            "[asub] started async sub-agent {sub_id} (pid={pid}, log={}) — result will notify $ANIX_INBOX",
            log_path.display()
        );
        return ExitCode::Success.into();
    }

    // Synchronous mode: stream child stdout/stderr directly, emit live start/finish frames.
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            if let Some(ref p) = temp_wal_to_clean {
                let _ = fs::remove_file(p);
            }
            eprintln!("asub: failed spawning sub-agent: {err}");
            return ExitCode::RuntimeError.into();
        }
    };
    let pid = child.id();

    let _ = send_ctl_frame(&CtlFrame::Subagent {
        id: sub_id.clone(),
        status: SubagentStatus::Started,
        pid: Some(pid),
        agent: Some(agent_label.clone()),
        model: Some(effective_model_display.clone()),
        task: Some(task_preview.clone()),
        is_async: false,
        exit_code: None,
    });

    let status = child.wait();
    let code = match status {
        Ok(st) => st.code().unwrap_or(1),
        Err(err) => {
            eprintln!("asub: failed waiting for sub-agent: {err}");
            1
        }
    };

    let _ = send_ctl_frame(&CtlFrame::Subagent {
        id: sub_id,
        status: SubagentStatus::Finished,
        pid: Some(pid),
        agent: Some(agent_label),
        model: Some(effective_model_display),
        task: Some(task_preview),
        is_async: false,
        exit_code: Some(code),
    });

    if let Some(ref p) = temp_wal_to_clean {
        let _ = fs::remove_file(p);
    }

    StdExitCode::from((code & 0xff) as u8)
}

fn env_non_empty(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

fn resolve_anix_bin() -> Result<PathBuf, String> {
    if let Some(explicit) = env_non_empty("ANIX_BIN") {
        let p = PathBuf::from(explicit);
        if is_executable(&p) {
            return Ok(p);
        }
    }
    if let Ok(exe) = env::current_exe() {
        let mut exe_candidates = vec![exe.clone()];
        if let Ok(canon) = fs::canonicalize(&exe)
            && canon != exe
        {
            exe_candidates.push(canon);
        }
        for cand_exe in exe_candidates {
            if let Some(dir) = cand_exe.parent() {
                // Dev build (`target/debug/asub` -> `target/debug/anix`)
                let sibling = dir.join("anix");
                if is_executable(&sibling) {
                    return Ok(sibling);
                }
                // FHS install (`~/.local/libexec/anix/tools/asub` -> `~/.local/bin/anix`)
                if let Some(prefix) = dir.parent().and_then(Path::parent).and_then(Path::parent) {
                    let fhs_bin = prefix.join("bin/anix");
                    if is_executable(&fhs_bin) {
                        return Ok(fhs_bin);
                    }
                }
            }
        }
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join("anix");
            if is_executable(&cand) {
                return Ok(cand);
            }
        }
    }
    if let Some(home) = env::var_os("HOME") {
        let local_bin = PathBuf::from(home).join(".local/bin/anix");
        if is_executable(&local_bin) {
            return Ok(local_bin);
        }
    }
    Err("cannot locate `anix` binary (checked $ANIX_BIN, sibling/FHS prefix, $PATH, ~/.local/bin/anix)".into())
}

fn resolve_agent_path(
    explicit: Option<&str>,
    cwd: &Path,
    home_dir: &Path,
) -> Result<PathBuf, String> {
    let config_agents = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir.join(".config"))
        .join("anix/agents");

    if let Some(spec) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        let expanded = expand_tilde(spec, home_dir);
        if expanded.is_file() {
            return Ok(fs::canonicalize(&expanded).unwrap_or(expanded));
        }
        let rel = cwd.join(&expanded);
        if rel.is_file() {
            return Ok(fs::canonicalize(&rel).unwrap_or(rel));
        }
        for cand in [
            config_agents.join(spec),
            config_agents.join(format!("{spec}.agent")),
        ] {
            if cand.is_file() {
                return Ok(fs::canonicalize(&cand).unwrap_or(cand));
            }
        }
        return Err(format!(
            "agent `{spec}` not found (checked path and `{}`)",
            config_agents.display()
        ));
    }

    if let Some(parent_agent) = env_non_empty("ANIX_AGENT") {
        let p = PathBuf::from(&parent_agent);
        if p.is_file() {
            return Ok(p);
        }
    }

    let fallback = env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir.join(".local/share"))
        .join("anix-agent/default.agent");
    if fallback.is_file() {
        return Ok(fallback);
    }

    Err("no agent script available (`$ANIX_AGENT` not set; pass `-a <name|path>`)".into())
}

fn expand_tilde(raw: &str, home_dir: &Path) -> PathBuf {
    if raw == "~" {
        return home_dir.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir.join(rest);
    }
    PathBuf::from(raw)
}

/// Resolve the child `--shell` specification while strictly preserving parent `approve-wrap`
/// governance (preventing sub-agents from escaping `ask`/`plan` approval policies).
fn resolve_child_shell(
    requested: Option<&str>,
    parent_shell: Option<&str>,
    sub_id: &str,
) -> Result<Option<String>, String> {
    let parent_has_approve_wrap = parent_shell
        .map(|s| s.contains("approve-wrap"))
        .unwrap_or(false);

    if parent_has_approve_wrap {
        if let Some(req) = requested {
            if req.trim().eq_ignore_ascii_case("none") {
                return Ok(Some("none".into()));
            }
            return Err(
                "cannot override approval-wrapped `--shell`; omit `--shell` to inherit parent policy or pass `--shell none`"
                    .into(),
            );
        }
        return Ok(parent_shell.map(|s| rewrite_approve_wrap_worker_id(s, sub_id)));
    }

    if let Some(req) = requested {
        return Ok(Some(req.trim().to_owned()));
    }
    if let Some(ps) = parent_shell
        && ps.trim().eq_ignore_ascii_case("none")
    {
        return Ok(Some("none".into()));
    }
    Ok(None)
}

/// Replace `--worker-id <OLD>` inside an `approve-wrap` shell chain with `--worker-id <SUB_ID>`
/// so inline approval cards clearly identify which sub-agent issued the command.
fn rewrite_approve_wrap_worker_id(chain: &str, sub_id: &str) -> String {
    let Some(idx) = chain.find("--worker-id ") else {
        return chain.to_owned();
    };
    let after_flag = &chain[idx + "--worker-id ".len()..];
    let trimmed = after_flag.trim_start();
    let leading_spaces = after_flag.len() - trimmed.len();
    let tok_len = if let Some(rest) = trimmed.strip_prefix('\'') {
        rest.find('\'').map(|end| end + 2).unwrap_or(trimmed.len())
    } else if let Some(rest) = trimmed.strip_prefix('"') {
        rest.find('"').map(|end| end + 2).unwrap_or(trimmed.len())
    } else {
        trimmed.find(char::is_whitespace).unwrap_or(trimmed.len())
    };
    let before = &chain[..idx + "--worker-id ".len() + leading_spaces];
    let after = &trimmed[tok_len..];
    format!("{before}'{}'{after}", sub_id.replace('\'', "'\\''"))
}

fn sanitize_id(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = clean.trim_matches('-');
    if trimmed.is_empty() {
        "sub".into()
    } else {
        trimmed.to_owned()
    }
}

fn clean_preview(raw: &str, max_chars: usize) -> String {
    let single: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (idx, ch) in single.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_asub_cli_flags_and_prompt() {
        let args: Vec<String> = [
            "--fork",
            "-m",
            "ds/deepseek-v4.1",
            "-a",
            "reviewer",
            "--id",
            "audit-1",
            "Review",
            "src/config.rs",
        ]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
        let opts = parse_args(&args).unwrap().unwrap();
        assert!(opts.fork);
        assert!(!opts.is_async);
        assert_eq!(opts.model.as_deref(), Some("ds/deepseek-v4.1"));
        assert_eq!(opts.agent.as_deref(), Some("reviewer"));
        assert_eq!(opts.id.as_deref(), Some("audit-1"));
        assert_eq!(opts.prompt, "Review src/config.rs");
    }

    #[test]
    fn rewrites_approve_wrap_worker_id_and_enforces_shell_guard() {
        let chain = "'/usr/local/bin/anix-agent' approve-wrap --ipc '/tmp/ap.sock' --worker-id 'main' -- msh";
        let inherited = resolve_child_shell(None, Some(chain), "sub-a1b2").unwrap();
        assert_eq!(
            inherited.as_deref(),
            Some(
                "'/usr/local/bin/anix-agent' approve-wrap --ipc '/tmp/ap.sock' --worker-id 'sub-a1b2' -- msh"
            )
        );
        // Pure-text downgrade (`--shell none`) is allowed.
        assert_eq!(
            resolve_child_shell(Some("none"), Some(chain), "sub-a1b2")
                .unwrap()
                .as_deref(),
            Some("none")
        );
        // Escaping `approve-wrap` to raw `sh` is rejected!
        assert!(resolve_child_shell(Some("/bin/sh"), Some(chain), "sub-a1b2").is_err());
    }
}
