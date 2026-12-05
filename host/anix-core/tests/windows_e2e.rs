#![cfg(windows)]
//! Native Windows end-to-end integration tests for Anix:
//! - `anix --doctor` (Named Pipe side-channel + LockFileEx sentinel lock)
//! - `msh` PowerShell 7 (`pwsh`) execution, UTF-8/CJK output, exit codes, Job Object timeout kill,
//!   and Rust watchdog backgrounding + Maildir `--reap-notify`
//! - Full `anix` + `anix-provider` (coprocess) + `msh` + `$env:ANIX_OUT` + Named Pipe `$env:ANIX_CTL`
//!   (`aplan`) + Tree WAL + `anix fsck` / `anix log` against a loopback mock OpenAI server
//! - WAL sentinel `LockFileEx` mutual exclusion with concurrent read-only access

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anix_core::wal::{WalError, WalStore, replay_file_readonly};
use std::collections::HashSet;

fn anix_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_anix"))
}

fn target_bin_dir() -> PathBuf {
    anix_bin().parent().expect("anix bin parent").to_path_buf()
}

fn companion_bin(name: &str) -> PathBuf {
    target_bin_dir().join(format!("{name}.exe"))
}

fn make_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "anix-win-e2e-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

#[test]
fn doctor_passes_on_native_windows() {
    let tmp = make_temp_dir("doctor");
    let cfg = tmp.join("config.toml");
    fs::write(
        &cfg,
        r#"
[defaults]
provider = "openai-responses"
shell = "msh"

[providers.openai-responses]
base_url = "http://127.0.0.1:1/v1"
api_key = "test-dummy-key"
"#,
    )
    .expect("write config");

    let out = Command::new(anix_bin())
        .args(["--doctor", "--config"])
        .arg(&cfg)
        .env("XDG_RUNTIME_DIR", &tmp)
        .output()
        .expect("run anix --doctor");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "anix --doctor failed (status={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    assert!(stdout.contains("[OK]   1."), "stdout:\n{stdout}");
    assert!(stdout.contains("[OK]   2."), "stdout:\n{stdout}");
    assert!(stdout.contains("[OK]   3."), "stdout:\n{stdout}");
    assert!(stdout.contains("[OK]   4."), "stdout:\n{stdout}");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn msh_executes_powershell_utf8_exit_codes_and_hard_timeout_kill() {
    let msh = companion_bin("msh");
    assert!(msh.is_file(), "expected msh.exe at {}", msh.display());

    // 1. UTF-8 CJK + quotes/special chars via -EncodedCommand
    let out = Command::new(&msh)
        .args(["-c", r#"Write-Output "你好 Anix 'Windows' & 100%""#])
        .output()
        .expect("run msh utf8");
    assert!(
        out.status.success(),
        "msh failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("你好 Anix 'Windows' & 100%"),
        "unexpected stdout: {stdout:?}"
    );

    // 2. Non-zero exit code propagation
    let out = Command::new(&msh)
        .args(["-c", "exit 7"])
        .output()
        .expect("run msh exit 7");
    assert_eq!(out.status.code(), Some(7));

    // 3. Hard timeout kill via Win32 Job Object
    let started = Instant::now();
    let out = Command::new(&msh)
        .args(["-c", "Start-Sleep -Seconds 30"])
        .env("ANIX_EXEC_TIMEOUT_SEC", "1")
        .env("ANIX_EXEC_KILL_ON_TIMEOUT", "1")
        .output()
        .expect("run msh timeout kill");
    assert_eq!(
        out.status.code(),
        Some(124),
        "expected exit 124 on hard timeout, got {:?}, stdout={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "timeout kill took too long: {:?}",
        started.elapsed()
    );
}

#[test]
fn msh_executes_cmd_metacharacters_and_preserves_exit_codes() {
    let out = Command::new(companion_bin("msh"))
        .env("MSH_WIN_SHELL", "cmd.exe")
        .args(["-c", r#"echo "anix & cmd" && exit /b 7"#])
        .output()
        .expect("run msh with cmd.exe");
    assert_eq!(out.status.code(), Some(7));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(r#""anix & cmd""#),
        "unexpected stdout: {stdout:?}"
    );
}

#[test]
fn msh_immediate_background_delivers_maildir_reap_notify() {
    let tmp = make_temp_dir("msh-bg");
    let inbox = tmp.join("inbox");
    let jobs = tmp.join("jobs");
    let msh = companion_bin("msh");

    let out = Command::new(&msh)
        .args(["-c", "Write-Output 'bg-job-done'"])
        .env("ANIX_EXEC_TIMEOUT_SEC", "0")
        .env("ANIX_INBOX", &inbox)
        .env("MSH_JOBS_DIR", &jobs)
        .output()
        .expect("run msh background");
    assert!(
        out.status.success(),
        "msh bg failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("started in background"),
        "expected background notice, got: {stdout}"
    );

    // Wait up to 10s for the detached Rust watchdog to finish pwsh and deliver Maildir notice.
    let new_dir = inbox.join("new");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut delivered = None;
    while Instant::now() < deadline {
        if let Ok(rd) = fs::read_dir(&new_dir) {
            for entry in rd.flatten() {
                if entry.path().is_file() {
                    delivered = fs::read_to_string(entry.path()).ok();
                    break;
                }
            }
        }
        if delivered.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }

    let msg = delivered.expect("expected Maildir completion notification from background msh job");
    assert!(msg.contains("exit_code=0"), "msg:\n{msg}");
    assert!(msg.contains("bg-job-done"), "msg:\n{msg}");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn wal_sentinel_lock_blocks_second_writer_but_allows_concurrent_readers() {
    let tmp = make_temp_dir("wal-lock");
    let wal_path = tmp.join("session.ctx.jsonl");

    let mut writer1 = WalStore::open(&wal_path).expect("first writer acquires lock");
    let _ = writer1.load_active_window(None).expect("load fresh wal");

    // Second writer MUST be blocked immediately.
    let err = WalStore::open(&wal_path).expect_err("second writer must fail with Locked");
    assert!(
        matches!(err, WalError::Locked(_)),
        "expected WalError::Locked, got {err:?}"
    );

    // Concurrent reader MUST succeed without ERROR_LOCK_VIOLATION.
    let mut visited = HashSet::new();
    let replayed = replay_file_readonly(&wal_path, None, &mut visited)
        .expect("concurrent readonly WAL replay must succeed while writer holds lock");
    assert!(replayed.is_fresh);

    drop(writer1);

    // After writer1 drops, another writer can acquire the lock immediately.
    let writer2 = WalStore::open(&wal_path).expect("writer2 acquires lock after drop");
    drop(writer2);

    let _ = fs::remove_dir_all(&tmp);
}

fn spawn_two_turn_mock_openai_server() -> (String, Arc<Mutex<Vec<String>>>, thread::JoinHandle<()>)
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let seen_bodies = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_bodies);

    let handle = thread::spawn(move || {
        // Turn 1: return a tool call running PowerShell, writing `$env:ANIX_OUT` and calling `aplan`.
        // Turn 2: return final text after observing tool output.
        for turn in 0..2 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut req_line = String::new();
            let _ = reader.read_line(&mut req_line);
            let mut content_len: usize = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_len];
            let _ = reader.read_exact(&mut body);
            seen_clone
                .lock()
                .expect("lock")
                .push(String::from_utf8_lossy(&body).into_owned());

            let sse = if turn == 0 {
                let cmd = r#"Write-Output 'win-tool-ok'; Set-Content -NoNewline -Path $env:ANIX_OUT -Value 'anix-out-win-payload'; aplan -d 'win-check'"#;
                let args_json = serde_json::json!({ "cmd": cmd }).to_string();
                let resp = serde_json::json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_1",
                        "status": "completed",
                        "output": [{
                            "type": "function_call",
                            "id": "fc_1",
                            "call_id": "call_1",
                            "name": "shell",
                            "arguments": args_json
                        }],
                        "usage": { "input_tokens": 10, "output_tokens": 5, "total_tokens": 15 }
                    }
                });
                format!("event: response.completed\ndata: {resp}\n\n")
            } else {
                let delta = serde_json::json!({
                    "type": "response.output_text.delta",
                    "delta": "all done on windows"
                });
                let resp = serde_json::json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_2",
                        "status": "completed",
                        "output": [],
                        "usage": { "input_tokens": 20, "output_tokens": 8, "total_tokens": 28 }
                    }
                });
                format!(
                    "event: response.output_text.delta\ndata: {delta}\n\nevent: response.completed\ndata: {resp}\n\n"
                )
            };

            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = stream.write_all(http.as_bytes());
            let _ = stream.flush();
        }
    });

    (format!("http://{addr}/v1"), seen_bodies, handle)
}

#[test]
fn full_anix_windows_loop_with_msh_anix_out_ctl_and_wal() {
    let tmp = make_temp_dir("full-loop");
    let (base_url, seen_bodies, server_handle) = spawn_two_turn_mock_openai_server();

    let cfg = tmp.join("config.toml");
    fs::write(
        &cfg,
        format!(
            r#"
[defaults]
provider = "openai-responses"
shell = "msh"

[providers.openai-responses]
base_url = "{base_url}"
api_key = "test-key"
mode = "oneshot"
"#
        ),
    )
    .expect("write config");

    let agent = tmp.join("win.agent");
    fs::write(
        &agent,
        "---\nname: win-agent\nprovider: openai-responses\nmodel: mock-model\nshell: msh\noutput: explicit\n---\nRun requested Windows commands.\n",
    )
    .expect("write agent");

    let wal_path = tmp.join("sess.ctx.jsonl");
    let out = Command::new(anix_bin())
        .arg("--config")
        .arg(&cfg)
        .arg("-c")
        .arg(&wal_path)
        .arg(&agent)
        .arg("verify windows")
        .env("XDG_RUNTIME_DIR", &tmp)
        .stdin(Stdio::null())
        .output()
        .expect("run anix full loop");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "anix failed (code={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );

    let _ = server_handle.join();

    // 1. `$env:ANIX_OUT` payload must be delivered to stdout in `output=explicit` mode.
    let bodies = seen_bodies.lock().expect("lock");
    assert_eq!(
        stdout.as_ref(),
        "anix-out-win-payload",
        "stderr={stderr}\nbodies={bodies:?}"
    );

    // 2. Turn 2 request to mock server must contain tool output `win-tool-ok` and `<windows_runtime>`.
    assert_eq!(bodies.len(), 2, "expected 2 LLM turns");
    assert!(
        bodies[0].contains("<windows_runtime>"),
        "turn 1 missing <windows_runtime>:\n{}",
        bodies[0]
    );
    assert!(
        bodies[1].contains("win-tool-ok"),
        "turn 2 missing tool output `win-tool-ok`:\n{}",
        bodies[1]
    );

    // 3. `anix fsck` & `anix log` must pass on the generated WAL.
    let fsck = Command::new(anix_bin())
        .args(["fsck"])
        .arg(&wal_path)
        .output()
        .expect("run anix fsck");
    assert!(
        fsck.status.success(),
        "anix fsck failed: {}",
        String::from_utf8_lossy(&fsck.stderr)
    );
    let log = Command::new(anix_bin())
        .args(["log"])
        .arg(&wal_path)
        .output()
        .expect("run anix log");
    assert!(log.status.success());

    let _ = fs::remove_dir_all(&tmp);
}
