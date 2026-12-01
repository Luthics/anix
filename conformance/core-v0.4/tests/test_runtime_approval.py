"""Exercise the real approval wrapper with harmless commands and independent peers."""
import json
import os
from pathlib import Path
import runpy
import shlex
import subprocess
import sys
import time

from offline_app import OfflineApp


class RuntimeApproval(OfflineApp):
    def setUp(self):
        super().setUp()
        self.approve = Path(os.environ["ANIX_RFC_BUILD_DIR"]) / "anix-approve"
        self.wrapped = self.root / "shell-peer"
        self.wrapped.write_text(f"""#!{sys.executable}
import json, os, sys
from pathlib import Path
Path("wrapped-call").write_text(json.dumps({{"args": sys.argv[1:], "cwd": os.getcwd()}}))
print("wrapped peer ran")
""")
        self.wrapped.chmod(0o700)
        self.observation = self.root / "wrapped-call"

    def chain(self, *gate):
        return [self.approve, *gate, "--", self.wrapped, "prefix value"]

    def detached(self, command, *gate):
        return subprocess.run([*self.chain(*gate), "-c", command], cwd=self.root, env=self.env,
                              stdin=subprocess.DEVNULL, capture_output=True, start_new_session=True, timeout=6)

    def through_core(self, command, *gate):
        self.script({"shell": shlex.join(map(str, self.chain(*gate)))})
        tool = {"type": "tool_call", "name": "shell", "id": "approval-test", "arguments": {"cmd": command}}
        frames = [[tool, {"type": "done", "finish_reason": "tool_calls"}],
                  [{"type": "text_delta", "text": "provider finished"}, {"type": "done", "finish_reason": "stop"}]]
        (self.root / "responses.json").write_text(json.dumps(frames))
        self.success("-q")
        ir = self.records(self.calls)[-1]["ir"]
        reply, = [row for row in ir if row.get("role") == "tool"]
        return reply

    # RFC §6.1-04 — 通过实际 Core 调用包装器，模型收到放行时的真实工具输出或拒绝诊断和状态锚点。
    # RFC §R4-02 — deny 默认只允许显式白名单，开启 --fail-on-deny 的独立包装器对同一拒绝项返回 75。
    # RFC §R4-06 — 独立 POSIX 包装器的规则由 Shell 链配置；对两种命令，实际 Core 记录不同交付。
    def test_deny_allowlist_and_fail_on_deny_control_actual_execution(self):
        gate = ["--mode", "deny", "--safe-cmd", "permitted"]
        allowed, rejected = "permitted literal argument", "rejected literal argument"
        accepted_reply = self.through_core(allowed, *gate)
        actual = json.loads(self.observation.read_text())
        self.observation.unlink()
        rejected_reply = self.through_core(rejected, *gate)
        hard = self.detached(rejected, *gate, "--fail-on-deny")
        # RFC-ASSERT §6.1-04, §R4-06
        self.assertEqual((accepted_reply["text"].splitlines(),
                          rejected_reply["text"].startswith(f'[t{rejected_reply["turn_id"]}] exit='),
                          "denied" in rejected_reply["text"].lower()),
                         ([f'[t{accepted_reply["turn_id"]}] exit=0', "wrapped peer ran"], True, True))
        # RFC-ASSERT §R4-02
        self.assertEqual((actual["args"], self.observation.exists(), hard.returncode, b"denied" in hard.stderr.lower()),
                         (["prefix value", "-c", allowed], False, 75, True))

    # RFC §6.1-01 — 放行后包装链下游收到独立的前置参数、-c、完整 Unicode 命令和原 cwd。
    # RFC §R4-03 — ask 中白名单跳过裁决器，外部裁决器退出 0/1 分别放行和拒绝，退出 2 无终端时返回 75。
    def test_external_decider_routing_and_fallback_without_a_controlling_terminal(self):
        note = self.root / "decider-input"
        decider = self.root / "decision"
        decider.write_text(f"""#!{sys.executable}
from pathlib import Path
import os, sys
Path("decider-input").write_bytes(sys.stdin.buffer.read())
print("fixture refused")
sys.exit(int(os.environ["FIXTURE_DECISION"]))
""")
        decider.chmod(0o700)
        options = ["--mode", "ask", "--safe-cmd", "permitted", "--decider", decider]
        for name, command, decision, executes, code, marker in (
                ("allowlist", "permitted 信息", 1, True, 0, b"wrapped peer ran"),
                ("decider-allow", "candidate 信息", 0, True, 0, b"wrapped peer ran"),
                ("decider-deny", "candidate 信息", 1, False, 126, b"fixture refused"),
                ("decider-tty", "candidate 信息", 2, False, 75, b"/dev/tty")):
            with self.subTest(case=name):
                self.observation.unlink(missing_ok=True)
                note.unlink(missing_ok=True)
                self.env["FIXTURE_DECISION"] = str(decision)
                result = self.detached(command, *options)
                if executes:
                    # RFC-ASSERT §6.1-01
                    self.assertEqual(json.loads(self.observation.read_text()),
                                     {"args": ["prefix value", "-c", command], "cwd": str(self.root)})
                observed = json.loads(note.read_bytes()) if note.exists() else None
                diagnostic = marker in (result.stdout + result.stderr)
                # RFC-ASSERT §R4-03
                self.assertEqual((result.returncode, self.observation.exists(),
                                  observed["cmd"] if observed else None, diagnostic),
                                 (code, executes, None if name == "allowlist" else command, True), result.stderr)

    # RFC §R4-05 — 同一真实裁决进程在短期限内被拒绝、在长期限内放行；重复白名单与包装器参数经实际 CLI 传递。
    # RFC §6.1-09 — 放行时保留被包装程序的固定参数、-c 和整条 UTF-8 命令，保持原工作目录。
    def test_decider_timeout_option_bounds_the_actual_wrapped_invocation(self):
        decider = self.root / "delayed-decision"
        decider.write_text(f"""#!{sys.executable}
import sys, time
from pathlib import Path
Path("timed-decision").write_bytes(sys.stdin.buffer.read())
time.sleep(2)
""")
        decider.chmod(0o700)
        command = "candidate: 中文 && two words"
        options = ["--mode", "ask", "--safe-cmd", "other-one", "--safe-cmd", "other-two",
                   "--decider", decider, "--fail-on-deny"]
        observation = self.root / "timed-decision"
        short = self.detached(command, *options, "--decider-timeout", "1")
        before = self.observation.exists()
        first = json.loads(observation.read_bytes())
        observation.unlink()
        long = self.detached(command, *options, "--decider-timeout", "4")
        second = json.loads(observation.read_bytes())
        # RFC-ASSERT §R4-05
        self.assertEqual((short.returncode != 0, before, first["cmd"], long.returncode, second["cmd"]),
                         (True, False, command, 0, command), (short.stderr, long.stderr))
        # RFC-ASSERT §6.1-09
        self.assertEqual(json.loads(self.observation.read_text()),
                         {"args": ["prefix value", "-c", command], "cwd": str(self.root)})

    # RFC §6.1-01 — 通过真实控制终端放行或编辑后，下游都按包装链协议收到唯一实际命令。
    # RFC §R4-04 — 裁决器退出 2 转真实 /dev/tty，分别输入 y、n 与 e，并核对实际执行或拒绝的结果。
    def test_external_decider_can_escalate_to_real_tty_yes_no_and_editor(self):
        helper = Path(__file__).resolve().parents[3] / "tests/terminal_fixture.py"
        fixture = runpy.run_path(str(helper))
        decider = self.root / "escalate"
        decider.write_text("#!/bin/sh\ncat >/dev/null\nexit 2\n")
        decider.chmod(0o700)
        editor = self.root / "editor"
        editor.write_text("#!/bin/sh\nprintf '%s\\n' 'edited command' > \"$1\"\n")
        editor.chmod(0o700)
        self.env.update(EDITOR=str(editor), TERM="dumb")
        for choice, expected, status in [(b"y\n", "original command", 0),
                                         (b"n\n", None, 126),
                                         (b"e\n", "edited command", 0)]:
            with self.subTest(choice=choice):
                self.observation.unlink(missing_ok=True)
                argv = [*self.chain("--mode", "ask", "--decider", decider), "-c", "original command"]
                with fixture["controlling_terminal"](argv, self.root, self.env) as (tty, proc):
                    fixture["read_until"](tty, b"Allow?")
                    os.write(tty, choice)
                    if choice == b"n\n":
                        fixture["read_until"](tty, b"Optional rejection reason")
                        os.write(tty, b"declined in fixture\n")
                    marker = b"User denied" if choice == b"n\n" else b"wrapped peer ran"
                    fixture["read_until"](tty, marker)
                    deadline = time.monotonic() + 5
                    while proc.poll() is None and time.monotonic() < deadline:
                        time.sleep(0.02)
                    rc = proc.poll()
                observed = json.loads(self.observation.read_text()) if self.observation.exists() else None
                if expected is not None:
                    # RFC-ASSERT §6.1-01
                    self.assertEqual(observed,
                                     {"args": ["prefix value", "-c", expected], "cwd": str(self.root)})
                # RFC-ASSERT §R4-04
                self.assertEqual((rc, observed is not None), (status, expected is not None))
