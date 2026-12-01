"""Witness the native Linux Landlock policy on private, otherwise writable files."""
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
import unittest


class Landlock(unittest.TestCase):
    def setUp(self):
        self.root = self.private_dir()
        # Keep these paths outside /tmp so cwd and runtime access are tested independently.
        area = self.private_dir("/dev/shm")
        self.cwd = area / "project"
        self.cwd.mkdir(mode=0o700)
        self.runtime = area / "runtime"
        self.protected = area / "unrelated.txt"
        self.paths = [self.cwd / "project-write", self.runtime / "anix/runtime-write", self.root / "tmp-write"]
        self.calls = self.cwd / "provider.jsonl"
        self.wal = self.root / "tree.wal"
        self.config = self.root / "config.toml"
        self.agent = self.root / "sandbox.agent"
        self.agent.write_text("Sandbox test fixture.")
        self.env = {"HOME": str(self.root), "XDG_RUNTIME_DIR": str(self.runtime), "PATH": "/usr/bin:/bin"}
        fixture = Path(__file__).resolve().parents[2] / "fixtures/ir_provider.py"
        provider = self.root / "provider"
        provider.write_text(f"#!{sys.executable}\n" + fixture.read_text())
        provider.chmod(0o700)
        self.config_base = f'[defaults]\nprovider="mock"\nmodel="offline"\nshell="/bin/sh"\n' \
                           f'[providers.mock]\nbin={json.dumps(str(provider))}\nmode="oneshot"\n'
        self.config.write_text(self.config_base)
        self.config.chmod(0o600)
        fmt = "printf %s written > "
        source = shlex.quote(str(self.protected))
        script = (
            f"if [ \"$(cat {source})\" = original ]; then printf 'READ-OK\\n'; fi; "
            f"if {{ {fmt}{source}; }} 2>/dev/null; then printf 'WRITE-OK\\n'; else printf 'WRITE-DENIED\\n'; fi; "
            + " && ".join(fmt + shlex.quote(str(path)) for path in self.paths)
        )
        call = {"type": "tool_call", "id": "sandbox", "name": "shell", "arguments": {"cmd": script}}
        (self.cwd / "responses.json").write_text(json.dumps([
            [call, {"type": "done", "finish_reason": "tool_calls"}],
            [{"type": "text_delta", "text": "done"}, {"type": "done", "finish_reason": "stop"}],
        ]))

    def private_dir(self, parent=None):
        folder = tempfile.TemporaryDirectory(prefix="anix-landlock-", dir=parent)
        self.addCleanup(folder.cleanup)
        return Path(folder.name)

    def observe(self, *options, unsupported=False):
        for path in [self.calls, self.wal, *self.paths]:
            path.unlink(missing_ok=True)
        self.protected.write_text("original")
        with tempfile.TemporaryDirectory(dir=self.root) as traces:
            prefix = Path(traces) / "trace"
            argv = ["strace", "-ff", "-qq", "-s", "256", "-o", prefix,
                    "-e", "trace=landlock_create_ruleset,landlock_add_rule,landlock_restrict_self,openat"]
            if unsupported:
                # Only the capability probe in this test process sees an unavailable syscall.
                argv.extend(["-e", "inject=landlock_create_ruleset:error=ENOSYS"])
            result = subprocess.run([*argv, os.environ["ANIX_RFC_BINARY"], "--config", self.config,
                                     "-q", "-c", self.wal, *options, self.agent, "--", "go"],
                                    cwd=self.cwd, env=self.env, input=b"", capture_output=True, timeout=18)
            logs = [file.read_text() for file in prefix.parent.glob("trace.*")]
        return result, logs

    def tool_output(self):
        requests = [json.loads(line) for line in self.calls.read_text().splitlines()]
        tool, = [row for row in requests[-1]["ir"] if row.get("role") == "tool"]
        return tool["text"]

    # RFC §3.1-09 — 在真实 Linux 子进程观察 Landlock 规则加载与启用，下游写入非授权目录被内核拒绝。
    # RFC §R8-07 — 同一份 Shell 在关闭时可写普通文件；启用后仍可读该文件，并可写 cwd、运行目录与 /tmp。
    def test_linux_landlock_restricts_only_shell_writes(self):
        off, unconfined = self.observe()
        self.assertEqual((off.returncode, off.stdout, self.protected.read_text()), (0, b"done", "written"), off.stderr)
        self.assertIn("WRITE-OK", self.tool_output())
        self.assertFalse(any("landlock_restrict_self(" in log for log in unconfined))

        for options, configured in [(("--sandbox",), False), (("--sandbox=strict",), False), ((), True)]:
            with self.subTest(options=options, config_enabled=configured):
                self.config.write_text(self.config_base + ("[sandbox]\nenabled=true\n" if configured else ""))
                result, logs = self.observe(*options)
                confined = [log for log in logs if re.search(r"landlock_restrict_self\([^\n]*\)\s+= 0$", log, re.M)]
                denied = rf'openat\([^\n]*"{re.escape(str(self.protected))}"[^\n]*O_WRONLY[^\n]*= -1 EACCES'
                # RFC-ASSERT §3.1-09
                self.assertEqual((result.returncode, result.stdout, len(confined),
                                  any("landlock_add_rule(" in log and re.search(denied, log) for log in confined)),
                                 (0, b"done", 1, True), result.stderr + "\n".join(confined).encode())
                tool = self.tool_output()
                # RFC-ASSERT §R8-07
                self.assertEqual((self.protected.read_text(), [path.read_text() for path in self.paths],
                                  "READ-OK" in tool, "WRITE-DENIED" in tool, "WRITE-OK" in tool),
                                 ("original", ["written"] * len(self.paths), True, True, False), tool)

    # RFC §3.1-10 — Linux 能力探测收到 ENOSYS 时，best-effort 继续而 strict 在创建 WAL 和调用 Provider 之前中止。
    # RFC §7.1-04 — 配置里的严格模式能触发相同的拒绝；CLI 的 best-effort 覆盖同一份配置。
    def test_linux_sandbox_modes_diverge_when_kernel_support_is_unavailable(self):
        self.config.write_text(self.config_base + "[sandbox]\nenabled=true\nstrict=true\n")
        for options, allowed in [(("--sandbox=best-effort",), True), (("--sandbox=strict",), False), ((), False)]:
            with self.subTest(options=options):
                result, traced = self.observe(*options, unsupported=True)
                log = "\n".join(traced)
                # RFC-ASSERT §3.1-10
                self.assertEqual(("ENOSYS" in log and "(INJECTED)" in log, "landlock_restrict_self(" in log,
                                  result.returncode, b"Landlock" in result.stderr),
                                 (True, False, 0 if allowed else 1, True), result.stderr)
                # RFC-ASSERT §7.1-04
                self.assertEqual((result.stdout, self.calls.exists(), self.wal.exists(), self.protected.read_text()),
                                 (b"done" if allowed else b"", allowed, allowed, "written" if allowed else "original"))
