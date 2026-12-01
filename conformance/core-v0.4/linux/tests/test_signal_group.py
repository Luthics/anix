"""Observe Core shutdown of one isolated tool process group on native Linux."""
import fcntl
import json
import os
from pathlib import Path
import re
import shlex
import signal
import subprocess
import sys
import tempfile
import time
import unittest


class SignalGroup(unittest.TestCase):
    # RFC §5.3-07 — 组长和孙进程收到 SIGTERM 后继续运行。SIGINT 触发 Core 向同一组发送 SIGTERM，随后发送 SIGKILL。
    # RFC §5.3-08 — SIGTERM 走同样的进程组清理、通知、放锁流程，退出状态为 143。
    def test_core_escalates_signals_for_a_resistant_tool_group(self):
        binary = os.environ["ANIX_RFC_BINARY"]
        fixture = Path(__file__).resolve().parents[2] / "fixtures/ir_provider.py"
        for incoming in (signal.SIGINT, signal.SIGTERM):
            with self.subTest(signal=incoming.name), tempfile.TemporaryDirectory() as directory:
                root = Path(directory).resolve()
                wal = root / "case.wal"
                notify = root / "notify"
                worker = root / "worker.py"
                worker.write_text("""import fcntl, json, os, signal, subprocess, sys, time
from pathlib import Path
role = sys.argv[1]

def stay_alive(*_):
    Path(role + ".term").touch()

signal.signal(signal.SIGTERM, stay_alive)
with Path(role + ".lock").open("wb") as sink:
    fcntl.flock(sink, fcntl.LOCK_EX)
    if role == "leader":
        subprocess.Popen([sys.executable, __file__, "member"])
    ready = Path(role + ".pending")
    ready.write_text(json.dumps({"pid": os.getpid(), "parent": os.getppid(), "group": os.getpgrp()}))
    ready.replace(role + ".ready")
    time.sleep(16)
    Path(role + ".natural-exit").touch()
""")
                provider = root / "provider"
                provider.write_text(f"#!{sys.executable}\n" + fixture.read_text())
                provider.chmod(0o700)
                config = root / "config.toml"
                config.write_text(f'[defaults]\nmodel="offline"\nprovider="mock"\nshell="/bin/sh"\n'
                                  f'[providers.mock]\nbin="{provider}"\nmode="oneshot"\n')
                config.chmod(0o600)
                agent = root / "signals.agent"
                agent.write_text("fixture")
                command = "exec " + shlex.join([sys.executable, str(worker), "leader"])
                (root / "responses.json").write_text(json.dumps([[
                    {"type": "text_delta", "text": "discard this partial reply"},
                    {"type": "tool_call", "id": "resistant", "name": "shell", "arguments": {"cmd": command}},
                    {"type": "done", "finish_reason": "tool_calls"},
                ]]))
                env = {"HOME": str(root), "ANIX_CONFIG": str(config), "PATH": "/usr/bin:/bin",
                       "XDG_RUNTIME_DIR": str(root / "run")}
                trace = root / "syscalls"
                argv = ["strace", "-ff", "-r", "-q", "-o", trace, "-e", "trace=kill",
                        binary, "-q", "-c", wal, "--notify", notify, agent, "--", "tool input"]
                with subprocess.Popen(argv, cwd=root, env=env, stdin=subprocess.DEVNULL,
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE) as wrapper:
                    group = None
                    try:
                        deadline = time.monotonic() + 7
                        roles = ("leader", "member")
                        while not all((root / f"{role}.ready").is_file() for role in roles):
                            self.assertIsNone(wrapper.poll(), "Core exited before the fixture group was ready")
                            self.assertLess(time.monotonic(), deadline, "waiting for both tool processes")
                            time.sleep(0.01)
                        leader, member = [json.loads((root / f"{role}.ready").read_bytes()) for role in roles]
                        self.assertEqual((leader["pid"], member["group"], member["parent"]),
                                         (leader["group"], leader["group"], leader["pid"]))
                        self.assertNotEqual(leader["group"], os.getpgrp())
                        group = leader["group"]
                        started = time.monotonic()
                        os.kill(leader["parent"], incoming)
                        out, err = wrapper.communicate(timeout=8)
                        elapsed = time.monotonic() - started
                    finally:
                        if wrapper.poll() is None:
                            if group is not None:
                                try:
                                    os.killpg(group, signal.SIGKILL)
                                except ProcessLookupError:
                                    pass
                            wrapper.kill()
                            wrapper.communicate()

                with wal.open("rb") as handle:
                    fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
                for role in roles:
                    with (root / f"{role}.lock").open("rb") as handle:
                        fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
                core_log = trace.with_suffix(f'.{leader["parent"]}').read_text()
                clock = 0.0
                delivered = []
                syscalls = re.findall(r"^\s*(\d+\.\d+)\s+(.+)$", core_log, re.M)
                for delta, call in syscalls:
                    clock += float(delta)
                    matched = re.fullmatch(rf"kill\(-{group}, (SIGTERM|SIGKILL)\)\s+=\s+0", call)
                    if matched:
                        delivered.append((matched[1], clock))
                observed_grace = delivered[-1][1] - delivered[0][1] if len(delivered) == 2 else None
                killed = ["killed by SIGKILL" in trace.with_suffix(f'.{member_id}').read_text()
                          for member_id in (leader["pid"], member["pid"])]
                notice, = (notify / "new").iterdir()
                headers, _, _ = notice.read_bytes().partition(b"\n\n")
                codes = [line for line in headers.splitlines() if line.startswith(b"Anix-Exit-Code: ")]
                status = 128 + incoming.value
                # RFC-ASSERT §5.3-07, §5.3-08
                self.assertEqual(([name for name, _ in delivered], observed_grace is not None and 0 <= observed_grace < 3.5,
                                  killed, [(root / f"{r}.term").is_file() for r in roles],
                                  any((root / f"{r}.natural-exit").exists() for r in roles), elapsed < 4.5,
                                  wrapper.returncode, out, codes),
                                 (["SIGTERM", "SIGKILL"], True, [True, True], [True, True], False, True,
                                  status, b"", [f"Anix-Exit-Code: {status}".encode()]), (elapsed, err, core_log))
