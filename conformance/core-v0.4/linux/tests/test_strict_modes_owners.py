"""Check the real st_uid gates with disposable Linux files and directories."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest


class StrictModesOwners(unittest.TestCase):
    def setUp(self):
        area = tempfile.TemporaryDirectory(prefix="anix-owners-")
        self.addCleanup(area.cleanup)
        self.root = Path(area.name).resolve()
        self.euid = os.geteuid()
        self.other_uid = 65534 if self.euid != 65534 else 65533
        self.env = {"HOME": str(self.root), "XDG_RUNTIME_DIR": str(self.root / "run"), "PATH": "/usr/bin:/bin"}
        self.calls = self.root / "provider.jsonl"
        self.config = self.root / "config.toml"
        self.agent = self.root / "ownership.agent"
        self.agent.write_text("Fixture for ownership checks.")
        self.driver = self.root / "provider"
        fixture = Path(__file__).resolve().parents[2] / "fixtures/ir_provider.py"
        self.install(self.driver, f"#!{sys.executable}\n" + fixture.read_text())
        self.base = f'[defaults]\nprovider="mock"\nmodel="offline"\nshell="/bin/sh"\n' \
                    f'[providers.mock]\nbin={json.dumps(str(self.driver))}\nmode="oneshot"\n'
        self.config.write_text(self.base)
        self.config.chmod(0o600)

    def install(self, path, text):
        path.parent.mkdir(mode=0o755, parents=True, exist_ok=True)
        path.write_text(text)
        path.chmod(0o755)

    def chown(self, path, uid):
        self.assertTrue(path.is_relative_to(self.root), path)
        if path.stat().st_uid == uid:
            return
        if self.euid == 0:
            os.chown(path, uid, -1)
        else:
            result = subprocess.run(["sudo", "-n", "chown", "--", str(uid), path],
                                    capture_output=True, timeout=6)
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(path.stat().st_uid, uid)

    @contextmanager
    def owner(self, path, uid):
        before = path.stat()
        self.chown(path, uid)
        try:
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), stat.S_IMODE(before.st_mode))
            yield
        finally:
            self.chown(path, before.st_uid)

    def invoke(self, *options):
        self.calls.unlink(missing_ok=True)
        return subprocess.run([os.environ["ANIX_RFC_BINARY"], "-q", "--config", self.config,
                               *options, self.agent, "--", "fixture input"],
                              cwd=self.root, env=self.env, input=b"", capture_output=True, timeout=9)

    # RFC §7.2-12 — 三阶段各核对文件与钩子目录属主，当前有效用户和 root 均许可，其他 UID 独立被拒。
    # RFC §7.2-13 — 外来 UID 的钩子不能写执行见证，并以 75 和实际违规路径报告。
    def test_all_hook_stages_check_the_owners_of_scripts_and_directories(self):
        performed = self.root / "hook-performed"
        shell_performed = self.root / "shell-performed"
        tool = {"type": "tool_call", "name": "shell", "id": "check-owner", "arguments": {"cmd": ": > shell-performed"}}
        (self.root / "responses.json").write_text(json.dumps([
            [tool, {"type": "done", "finish_reason": "tool_calls"}],
            [{"type": "text_delta", "text": "continued"}, {"type": "done", "finish_reason": "stop"}],
        ]))
        for name in ("pre-context.d", "pre-tool.d", "post-tool.d"):
            stage = self.root / "hooks" / name
            hook = stage / "10-test"
            read = "cat" if name == "pre-context.d" else "cat >/dev/null"
            self.install(hook, f"#!/bin/sh\n: > hook-performed\n{read}\n")
            for target, uid in [(hook, self.euid), (stage, self.euid), (hook, 0), (stage, 0),
                                (hook, self.other_uid), (stage, self.other_uid)]:
                with self.subTest(stage=name, target=target.name, uid=uid), self.owner(target, uid):
                    performed.unlink(missing_ok=True)
                    shell_performed.unlink(missing_ok=True)
                    result = self.invoke()
                    allowed = uid in (0, self.euid)
                    # RFC-ASSERT §7.2-12
                    self.assertEqual((result.returncode, performed.exists(), result.stdout),
                                     (0, True, b"continued") if allowed else (75, False, b""), result.stderr)
                    if not allowed:
                        # RFC-ASSERT §7.2-13
                        self.assertEqual((b"StrictModes" in result.stderr, str(target).encode() in result.stderr,
                                          str(uid).encode() in result.stderr, shell_performed.exists()),
                                         (True, True, True, name == "post-tool.d"), result.stderr)
            hook.unlink()

    # RFC §7.2-14 — 默认 Provider 和显式压缩器都通过同样的真实属主门禁。
    # RFC §7.2-15 — 外来 UID 被拒后没有执行对应组件或交付输出，诊断包含具体文件。
    def test_the_provider_and_external_compactor_check_executable_ownership(self):
        compact = self.root / "summarizer"
        record = self.root / "compact-received"
        self.install(compact, "#!/bin/sh\ncat > compact-received\nprintf 'fixture summary'\n")
        for component in (self.driver, compact):
            folding = component == compact
            extra = f'\n[compact]\nbin={json.dumps(str(compact))}\n' if folding else ""
            self.config.write_text(self.base + extra)
            for uid in dict.fromkeys((self.euid, 0, self.other_uid)):
                with self.subTest(component=component.name, uid=uid), self.owner(component, uid):
                    record.unlink(missing_ok=True)
                    options = ("--compact-threshold", "1") if folding else ("--no-compact",)
                    result = self.invoke(*options)
                    allowed = uid in (0, self.euid)
                    # RFC-ASSERT §7.2-14
                    self.assertEqual((result.returncode, record.exists(), self.calls.exists()),
                                     (0 if allowed else 75, folding and allowed, allowed), result.stderr)
                    # RFC-ASSERT §7.2-15
                    self.assertEqual((result.stdout, str(component).encode() in result.stderr,
                                      b"StrictModes" in result.stderr),
                                     (b"answer", False, False) if allowed else (b"", True, True), result.stderr)
