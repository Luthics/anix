"""Trace an actual Core interrupt while an offline Provider still owns its process group."""
import fcntl
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tempfile
import time
import unittest


def kill_group(group):
    try:
        os.killpg(group, signal.SIGKILL)
    except ProcessLookupError:
        pass


def wait_for(process, description, read, diagnostics):
    deadline = time.monotonic() + 6
    while time.monotonic() < deadline and process.poll() is None:
        if value := read():
            return value
        time.sleep(0.01)
    raise AssertionError(f"waiting for {description}, rc={process.poll()}, stderr={diagnostics.read_bytes()!r}")


class ProviderShutdown(unittest.TestCase):
    def observe(self, incoming, *, close_stdout=False, pidfd_error=None):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            mock = root / "provider"
            mock.write_text(f"""#!{sys.executable}
import json, os, signal, sys, time
from pathlib import Path

def acknowledge(*_):
    Path("saw-term").touch()

signal.signal(signal.SIGTERM, acknowledge)
for line in sys.stdin.buffer:
    json.loads(line)
print(json.dumps({{"type": "text_delta", "text": "uncommitted provider text"}}), flush=True)
if {close_stdout!r}:
    print(json.dumps({{"type": "done", "finish_reason": "stop"}}), flush=True)
    os.close(1)
Path("starting").write_text(json.dumps({{"pid": os.getpid(), "parent": os.getppid(), "group": os.getpgrp()}}))
Path("starting").replace("ready")
time.sleep(15)
Path("natural-exit").touch()
""")
            mock.chmod(0o700)
            config = root / "config.toml"
            config.write_text('[defaults]\nmodel="offline"\nprovider="mock"\nshell="/bin/sh"\n'
                              f'[providers.mock]\nbin={json.dumps(str(mock))}\nmode="oneshot"\n')
            config.chmod(0o600)
            agent = root / "provider.agent"
            agent.write_text("test prompt")
            wal = root / "session.wal"
            notify = root / "notify"
            stdout = root / "stdout"
            stderr = root / "stderr"
            traces = root / "syscalls"
            env = {"HOME": str(root), "PATH": "/usr/bin:/bin", "XDG_RUNTIME_DIR": str(root / "run")}
            argv = ["strace", "-ff", "-q", "-r", "-s", "256", "-o", traces, "-e", "trace=kill,pidfd_open,read"]
            if pidfd_error is not None:
                argv.extend(["-e", f"inject=pidfd_open:error={pidfd_error}"])
            argv.extend([os.environ["ANIX_RFC_BINARY"], "-q", "--config", config, "-c", wal,
                         "--notify", notify, "--notify-id", "provider-exit", agent, "--", "provider input"])
            with stdout.open("wb") as out, stderr.open("wb") as err:
                wrapper = subprocess.Popen(argv, env=env, cwd=root, stdin=subprocess.DEVNULL,
                                           stdout=out, stderr=err, start_new_session=True)
            provider = None
            try:
                ready = root / "ready"
                peer = wait_for(wrapper, "Provider consumes the request", lambda: ready.is_file()
                                and json.loads(ready.read_bytes()), stderr)
                self.assertEqual((peer["pid"], os.getpgid(peer["parent"])), (peer["group"], wrapper.pid))
                self.assertNotEqual(peer["group"], wrapper.pid)
                provider = peer["group"]
                core_log = traces.with_suffix(f'.{peer["parent"]}')
                provider_log = traces.with_suffix(f".{provider}")
                if close_stdout:
                    # Core only enters the wait on this still-live PID once it has consumed EOF.
                    wait_for(wrapper, "Core enters the post-EOF child wait",
                             lambda: f"pidfd_open({provider}, 0)" in core_log.read_text(), stderr)
                else:
                    wait_for(wrapper, "Core reads the unfinished assistant text",
                             lambda: "uncommitted provider text" in core_log.read_text(), stderr)
                os.kill(peer["parent"], incoming)
                try:
                    wrapper.wait(timeout=4.5)
                    completed = True
                except subprocess.TimeoutExpired:
                    completed = False
                trace = core_log.read_text()
                # Take the observable state before forcibly cleaning up a test that timed out.
                with wal.open("rb") as handle:
                    try:
                        fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        unlocked = True
                    except BlockingIOError:
                        unlocked = False
                    rows = [json.loads(line) for line in handle]
                notices = [path.read_bytes().partition(b"\n\n")[0].splitlines()
                           for path in sorted((notify / "new").glob("*"))]
                result = {
                    "completed": completed, "status": wrapper.returncode, "unlocked": unlocked,
                    "acknowledged": (root / "saw-term").exists(),
                    "natural_exit": (root / "natural-exit").exists(),
                    "killed_by_core": completed and "killed by SIGKILL" in provider_log.read_text(),
                    "stdout": stdout.read_bytes(), "persisted_assistant": [r for r in rows if r.get("role") == "assistant"],
                    "notices": [dict(h.split(b": ", 1) for h in head
                                     if h.startswith((b"Anix-Exit-Code:", b"Anix-In-Reply-To:"))) for head in notices],
                }
                diagnostics = stderr.read_bytes()
            finally:
                if wrapper.poll() is None:
                    if provider is not None:
                        kill_group(provider)
                    kill_group(wrapper.pid)
                    wrapper.wait(timeout=4)

            clock = 0.0
            sent = []
            denied = set()
            for delta, call in re.findall(r"^\s*(\d+\.\d+)\s+(.+)$", trace, re.M):
                clock += float(delta)
                matched = re.fullmatch(rf"kill\(-{provider}, (SIGTERM|SIGKILL)\)\s+=\s+0", call)
                if matched:
                    sent.append((matched[1], clock))
                if sent and (error := re.fullmatch(
                        rf"pidfd_open\({provider}, 0\)\s+=\s+-1 ([A-Z]+) .*\(INJECTED\)", call)):
                    denied.add(error[1])
            result.update(signals=[name for name, _ in sent], pidfd_errors=denied,
                          timely=len(sent) == 2 and 0 <= sent[1][1] - sent[0][1] < 3.5)
            actions = [line for line in trace.splitlines() if "kill(" in line or "pidfd_open(" in line]
            return result, (diagnostics, "\n".join(actions))

    def expected(self, incoming, pidfd_error=None):
        status = 128 + incoming.value
        return {
            "completed": True, "signals": ["SIGTERM", "SIGKILL"], "timely": True, "acknowledged": True,
            "killed_by_core": True, "natural_exit": False, "status": status,
            "pidfd_errors": set() if pidfd_error is None else {pidfd_error}, "stdout": b"", "unlocked": True,
            "persisted_assistant": [],
            "notices": [{b"Anix-In-Reply-To": b"provider-exit", b"Anix-Exit-Code": str(status).encode()}],
        }

    # RFC §5.3-15 — Provider 已发出半成品且确认 TERM，但继续运行。两种中断信号都必须在宽限内杀死它，且不提交半成品。
    # RFC §4.3-52 — 从仍在推理的 Provider 返回后，核对唯一的退出通知携带关联 ID 和正确的信号退出码。
    def test_signals_reap_the_resistant_streaming_provider(self):
        for incoming in (signal.SIGINT, signal.SIGTERM):
            with self.subTest(signal=incoming.name):
                result, diagnostics = self.observe(incoming)
                # RFC-ASSERT §5.3-15, §4.3-52
                self.assertEqual(result, self.expected(incoming), diagnostics)

    # RFC §5.3-16 — Provider 已发 done 并关闭 stdout。在 syscall 记录确认 Core 等待仍活着的子进程之后发送信号。
    def test_signals_reap_the_provider_waiting_after_stdout_eof(self):
        for incoming in (signal.SIGINT, signal.SIGTERM):
            with self.subTest(signal=incoming.name):
                result, diagnostics = self.observe(incoming, close_stdout=True)
                # RFC-ASSERT §5.3-16
                self.assertEqual(result, self.expected(incoming), diagnostics)

    # RFC §5.3-17 — 在真正的终止等待中让 pidfd_open 分别返回 ENOSYS 和 EPERM，并从同一进程的 syscall 记录确认命中。
    # RFC §5.3-18 — 两种信号在 pidfd 不可用时仍须升级至 SIGKILL、完成退出通知并释放 WAL 锁。
    def test_signals_reap_the_provider_when_pidfd_is_unavailable(self):
        for pidfd_error in ("ENOSYS", "EPERM"):
            for incoming in (signal.SIGINT, signal.SIGTERM):
                with self.subTest(pidfd_error=pidfd_error, signal=incoming.name):
                    result, diagnostics = self.observe(incoming, pidfd_error=pidfd_error)
                    # RFC-ASSERT §5.3-17, §5.3-18
                    self.assertEqual(result, self.expected(incoming, pidfd_error), diagnostics)
