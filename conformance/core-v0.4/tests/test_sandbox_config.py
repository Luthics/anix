"""Verify the public sandbox option and its observable platform selection."""
import json
import re
import subprocess

from offline_app import OfflineApp


class SandboxConfig(OfflineApp):
    # RFC §3.1-07 — 未知 CLI 沙箱模式在进入运行时前被拒绝。
    # RFC §5.4-06 — CLI 非法值及 TOML 字段类型错误都返回 2，且不写 WAL、不调用 Provider。
    def test_sandbox_rejects_invalid_cli_and_config_before_starting(self):
        self.script({"shell": "/bin/sh"})
        for options, extra, diagnostic in [
            (("--sandbox=unexpected",), "", b"--sandbox"),
            ((), '[sandbox]\nenabled = "yes"\n', b"enabled"),
        ]:
            with self.subTest(options=options):
                self.configure(extra=extra)
                result = self.invoke("-q", "-c", self.wal, *options)
                # RFC-ASSERT §3.1-07, §5.4-06
                self.assertEqual((result.returncode, diagnostic in result.stderr, result.stdout,
                                  self.wal.exists(), self.calls.exists()), (2, True, b"", False, False), result.stderr)

    # RFC §3.1-08 — 公共选项的裸形式等同 best-effort；无 Landlock 时 strict 阻止 Provider 与 Shell。
    # RFC §R8-06 — 参考实现的降级诊断和退出行为与实际平台探测一致；支持时 Shell 能完成迭代。
    def test_sandbox_modes_follow_the_reported_platform_capability(self):
        doctor = subprocess.run([self.binary, "--doctor"], cwd=self.root, env=self.env,
                                input=b"", capture_output=True, timeout=8)
        abi = re.search(rb"landlock_abi=(None|Some\(([1-9][0-9]*)\))", doctor.stdout)
        self.assertIsNotNone(abi, doctor.stdout + doctor.stderr)
        supported = abi[2] is not None
        self.script({"shell": "/bin/sh"})
        frame = {"type": "tool_call", "id": "sandbox-test", "name": "shell",
                 "arguments": {"cmd": "printf sandbox-child"}}
        responses = [[frame, {"type": "done", "finish_reason": "tool_calls"}],
                     [{"type": "text_delta", "text": "finished"}, {"type": "done", "finish_reason": "stop"}]]
        (self.root / "responses.json").write_text(json.dumps(responses))
        for mode in ("--sandbox", "--sandbox=best-effort", "--sandbox=strict"):
            with self.subTest(mode=mode, supported=supported):
                result = self.invoke("-q", "-c", self.wal, mode)
                ran = supported or mode != "--sandbox=strict"
                self.assertIs(self.calls.exists(), ran, result.stderr)
                tools = [row["text"] for row in self.records(self.calls)[-1]["ir"] if row.get("role") == "tool"] if ran else []
                # RFC-ASSERT §3.1-08, §R8-06
                self.assertEqual((result.returncode, result.stdout, b"Landlock" in result.stderr,
                                  len(tools), bool(tools and "sandbox-child" in tools[0]), self.wal.exists()),
                                 (0 if ran else 1, b"finished" if ran else b"", not supported,
                                  int(ran), ran, ran), result.stderr)
                self.wal.unlink(missing_ok=True)
