"""Observe independent WAL contenders waiting on a real Linux flock."""
import fcntl
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest


class WalLockWait(unittest.TestCase):
    # RFC §3.1-25 — 两个 Core 已实际遭遇同一 WAL 的独占锁冲突。取消第一个后，释放原锁才允许第二个正常续跑。
    # RFC §4.3-62 — 尚在等锁的进程也应回传一次关联退出通知，且无 Provider 调用。
    # RFC §5.2-56 — 取消与移交期间保持原 WAL，唯一的后续写者从原会话重放并追加新节点。
    def test_cancelled_wal_waiter_does_not_disturb_the_next_waiter(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            binary = os.environ["ANIX_RFC_BINARY"]
            fixture = Path(__file__).resolve().parents[2] / "fixtures/ir_provider.py"
            driver = root / "provider"
            driver.write_text(f"#!{sys.executable}\n" + fixture.read_text())
            driver.chmod(0o700)
            config = root / "config.toml"
            config.write_text(f'[defaults]\nprovider="mock"\nmodel="offline"\nshell="none"\n'
                              f'[providers.mock]\nbin="{driver}"\nmode="oneshot"\n')
            config.chmod(0o600)
            env = {"HOME": str(root), "ANIX_CONFIG": str(config), "PATH": "/usr/bin:/bin",
                   "XDG_RUNTIME_DIR": str(root / "runtime")}
            agent = root / "fixture.agent"
            agent.write_text("committed system")
            wal = root / "history.wal"
            base = [binary, "-q", "-c", wal, "--no-compact"]
            seed = subprocess.run([*base, agent, "--", "seed input"], env=env, cwd=root, input=b"",
                                  capture_output=True, timeout=8)
            self.assertEqual(seed.returncode, 0, seed.stderr)
            prefix = wal.read_bytes()
            calls = root / "provider.jsonl"
            original_session = json.loads(calls.read_text())["env"]["ANIX_SESSION_ID"]
            calls.unlink()

            contenders = []
            try:
                with wal.open("rb") as holder:
                    fcntl.flock(holder, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    for label in ("cancelled", "surviving"):
                        argv = ["strace", "-ff", "-qq", "-yy", "-e", "trace=flock", "-o", root / label, *base,
                                "--lock-wait", "--notify", root / f"notice-{label}", "--notify-id", label,
                                agent, "--", label]
                        process = subprocess.Popen(argv, env=env, cwd=root, stdin=subprocess.DEVNULL,
                                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                                   start_new_session=True)
                        contenders.append(process)
                    cancelled, surviving = contenders
                    waiting = {}
                    deadline = time.monotonic() + 7
                    while len(waiting) != len(contenders) and time.monotonic() < deadline:
                        for label, process in zip(("cancelled", "surviving"), contenders):
                            self.assertIsNone(process.poll(), f"{label} exited before the holder released the lock")
                            for trace in root.glob(f"{label}.*"):
                                if any(f"<{wal}>" in row and "LOCK_EX|LOCK_NB" in row and "EAGAIN" in row
                                       for row in trace.read_text().splitlines()):
                                    waiting[label] = int(trace.suffix[1:])
                        if len(waiting) != len(contenders):
                            time.sleep(0.01)
                    self.assertEqual(set(waiting), {"cancelled", "surviving"})
                    os.kill(waiting["cancelled"], signal.SIGINT)
                    out, err = cancelled.communicate(timeout=6)
                    with wal.open("rb") as probe:
                        with self.assertRaises(BlockingIOError):
                            fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    # RFC-ASSERT §3.1-25, §5.2-56
                    self.assertEqual((cancelled.returncode, out, surviving.poll(), calls.exists(), wal.read_bytes()),
                                     (130, b"", None, False, prefix), err)
                    notice, = (root / "notice-cancelled/new").iterdir()
                    tags = notice.read_bytes().split(b"\n\n", 1)[0].splitlines()
                    # RFC-ASSERT §4.3-62
                    self.assertTrue({b"Anix-Exit-Code: 130", b"Anix-In-Reply-To: cancelled",
                                     b"Anix-From: fixture"}.issubset(tags))

                out, err = surviving.communicate(timeout=8)
                call, = [json.loads(line) for line in calls.read_bytes().splitlines()]
                saved = wal.read_bytes()
                # RFC-ASSERT §3.1-25, §5.2-56
                self.assertEqual((surviving.returncode, out, saved.startswith(prefix), call["env"]["ANIX_SESSION_ID"],
                                  [row["text"] for row in call["ir"] if row.get("role") == "user"]),
                                 (0, b"answer", True, original_session, ["seed input", "surviving"]), err)
                with wal.open("rb") as probe:
                    fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
            finally:
                for process in contenders:
                    if process.poll() is None:
                        try:
                            os.killpg(process.pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                    process.communicate(timeout=5)
