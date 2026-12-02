"""Exercise the real approval wrapper with harmless commands and independent peers."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import runpy
import shlex
import subprocess
import sys
import time

from offline_app import OfflineApp
from test_maildir import envelope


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

    def prepare_core_approval(self, command, *gate):
        self.script({"shell": shlex.join(map(str, self.chain(*gate)))})
        tool = {"type": "tool_call", "name": "shell", "id": "approval-test", "arguments": {"cmd": command}}
        frames = [[tool, {"type": "done", "finish_reason": "tool_calls"}],
                  [{"type": "text_delta", "text": "provider finished"}, {"type": "done", "finish_reason": "stop"}]]
        (self.root / "responses.json").write_text(json.dumps(frames))

    def through_core(self, command, *gate):
        self.prepare_core_approval(command, *gate)
        self.success("-q")
        ir = self.records(self.calls)[-1]["ir"]
        reply, = [row for row in ir if row.get("role") == "tool"]
        return reply

    def core_argv(self):
        return [self.binary, "-q", "-c", self.wal, "--no-compact", "--notify", self.root / "notify",
                "--notify-id", "approval-cycle"]

    @staticmethod
    def policy_is_running(marker):
        try:
            os.kill(int(marker.read_text()), 0)
        except ProcessLookupError:
            return False
        return True

    def wait_for_policy_reap(self, marker):
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            if marker.exists() and not self.policy_is_running(marker):
                return
            time.sleep(0.02)
        self.fail(f"decider was not reaped after writing {marker.name}")

    def run_with_retained_decider_pipe(self, env, marker, release):
        argv = [*self.core_argv(), self.agent, "--", "approval request"]
        with subprocess.Popen(argv, cwd=self.root, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, start_new_session=True) as proc:
            try:
                self.wait_for_policy_reap(marker)
                before_release = proc.wait(timeout=3.5)
            except subprocess.TimeoutExpired:
                before_release = None
            finally:
                # Keep the helper's EOF outside the deadline, and always release it before cleanup.
                release.touch()
                try:
                    stdout, stderr = proc.communicate(timeout=6)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.communicate(timeout=3)
                    raise
        return before_release, proc.returncode, stdout, stderr

    @contextmanager
    def approval_terminal(self):
        helper = Path(__file__).resolve().parents[3] / "tests/terminal_fixture.py"
        fixture = runpy.run_path(str(helper))
        read_until = fixture["read_until"]
        prompt = b"approval-test$ "
        self.env.update(TERM="dumb", PS1=prompt.decode())
        self.prepare_core_approval("candidate command", "--mode", "ask")
        argv = [*self.core_argv(), "--trace-fd=3", self.agent]
        pipeline = "printf 'approval request' | " + shlex.join(map(str, argv))
        (self.root / "start-pipeline").write_text(pipeline + " 3>trace.jsonl >payload\n")
        shell = ["/bin/bash", "--noprofile", "--norc", "-i"]
        with fixture["controlling_terminal"](shell, self.root, self.env) as (tty, _):
            read_until(tty, prompt)
            os.write(tty, b"stty -g > tty-before\n")
            read_until(tty, prompt)
            os.write(tty, b". ./start-pipeline\n")
            read_until(tty, b"Allow?")
            yield tty, prompt, read_until

    def observe_recovered_terminal(self, tty, prompt, read_until):
        os.write(tty, b'printf "%s" "$?" > status; stty -g > tty-after; printf recovered | cat > recovery\n')
        read_until(tty, prompt)
        os.write(tty, b"exit\n")
        mode_restored = (self.root / "tty-before").read_bytes() == (self.root / "tty-after").read_bytes()
        return (self.root / "status").read_bytes(), mode_restored, (self.root / "recovery").read_bytes()

    # RFC §6.1-11 — Core 启动审批包装链。真实终端选 y 后下游须按原 argv 执行，选 n 后模型收到人工拒绝原因。
    # RFC §R4-07 — 在启用 Bash 作业控制的前台管道中输入人工作答，无需终端外干预就能回到同一个 shell。
    def test_manual_approval_accepts_input_under_core_job_control(self):
        for choice in (b"y", b"n"):
            with self.subTest(choice=choice):
                self.calls.unlink(missing_ok=True)
                self.wal.unlink(missing_ok=True)
                self.observation.unlink(missing_ok=True)
                diagnostic = ""
                with self.approval_terminal() as (tty, prompt, read_until):
                    os.write(tty, choice + b"\n")
                    try:
                        if choice == b"n":
                            read_until(tty, b"Optional rejection reason")
                            os.write(tty, b"operator declined\n")
                        read_until(tty, prompt)
                    except AssertionError as error:
                        diagnostic = str(error)
                        # Recover the PTY even when the approval process is stopped.
                        os.write(tty, b"\x03")
                        read_until(tty, prompt)
                    terminal_result = self.observe_recovered_terminal(tty, prompt, read_until)
                requests = self.records(self.calls)
                outputs = [row["text"] for row in requests[-1]["ir"] if row.get("role") == "tool"]
                observed = json.loads(self.observation.read_text()) if self.observation.exists() else None
                approved = choice == b"y"
                expected_call = {"args": ["prefix value", "-c", "candidate command"], "cwd": str(self.root)}
                expected_output = "wrapped peer ran" if approved else "operator declined"
                # RFC-ASSERT §6.1-11, §R4-07
                self.assertEqual((not diagnostic, terminal_result, (self.root / "payload").read_bytes(),
                                  len(requests), observed,
                                  len(outputs), any(expected_output in output for output in outputs)),
                                 (True, (b"0", True, b"recovered"), b"provider finished", 2,
                                  expected_call if approved else None, 1, True), diagnostic)

    # RFC §1.2-02 — 审批正在等待时只送一个终端 Ctrl+C，随后原 Bash 的终端状态和新管道仍可用。
    # RFC §5.3-23 — 在六个独立会话刚看到提示时按 Ctrl+C，覆盖 Darwin 等待竞争；验证退出 130、投递通知和闭合叶续跑。
    def test_ctrl_c_during_core_approval_restores_the_terminal_and_a_closed_leaf(self):
        for trial in range(6):
            with self.subTest(trial=trial):
                self.calls.unlink(missing_ok=True)
                self.wal.unlink(missing_ok=True)
                with self.approval_terminal() as (tty, prompt, read_until):
                    os.write(tty, b"\x03")
                    terminal_output = read_until(tty, prompt)
                    status, mode_restored, recovery = self.observe_recovered_terminal(tty, prompt, read_until)
                # RFC-ASSERT §1.2-02
                self.assertEqual((mode_restored, recovery), (True, b"recovered"))
                events = self.records(self.trace)
                end, = [row for row in events if row["type"] == "run_end"]
                cycle, = [row for row in events if row["type"] == "cycle_end"]
                notice, = (self.root / "notify/new").iterdir()
                headers, _ = envelope(notice)
                notice.unlink()
                first_requests = len(self.records(self.calls))
                (self.root / "responses.json").unlink()
                resumed = self.invoke("-q", "-c", self.wal, "--leaf", str(end.get("leaf_id")), args=("after interrupt",))
                ir = self.records(self.calls)[0]["ir"] if self.calls.exists() else []
                open_tool_replayed = any(row.get("tool_calls") or row.get("role") == "tool" for row in ir)
                users = [row["text"] for row in ir if row.get("role") == "user"]
                # RFC-ASSERT §5.3-23
                self.assertEqual((status, first_requests, self.observation.exists(), (self.root / "payload").read_bytes(),
                                  end["exit_code"], cycle["reason"], headers.get("Anix-Exit-Code"),
                                  headers.get("Anix-In-Reply-To"), resumed.returncode, resumed.stdout,
                                  open_tool_replayed, users),
                                 (b"130", 1, False, b"", 130, "interrupted", "130", "approval-cycle", 0, b"answer",
                                  False, ["approval request", "after interrupt"]), (terminal_output, resumed.stderr))

    # RFC §5.4-13 — 包装器因显式硬拒绝或没有控制终端请求介入时，Core 以 75 终止，不派发后续推理。
    # RFC §5.4-14 — 已实际读取请求的裁决进程超过期限会被回收，Core 同样以 75 终止。
    # RFC §R4-08 — 缺少 /dev/tty 或 deny --fail-on-deny 时均不启动被包装的 Shell。
    def test_hard_approval_denial_stops_core_before_the_next_provider_request(self):
        decider = self.root / "slow-policy"
        decider.write_text(f"""#!{sys.executable}
import os, sys, time
from pathlib import Path
sys.stdin.buffer.read()
Path("slow-policy-pid").write_text(str(os.getpid()))
time.sleep(12)
""")
        decider.chmod(0o700)
        timeout_gate = ("--mode", "ask", "--decider", decider, "--decider-timeout", "2")
        cases = (("--mode", "deny", "--fail-on-deny"), ("--mode", "ask"), timeout_gate)
        for gate in cases:
            with self.subTest(gate=gate):
                self.calls.unlink(missing_ok=True)
                self.wal.unlink(missing_ok=True)
                self.prepare_core_approval("candidate command", *gate)
                with self.trace.open("wb") as trace:
                    argv = [*self.core_argv(), f"--trace-fd={trace.fileno()}", self.agent, "--", "approval request"]
                    result = subprocess.run(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                            capture_output=True, start_new_session=True, pass_fds=(trace.fileno(),),
                                            timeout=8)
                events = self.records(self.trace)
                cycle, = [row for row in events if row["type"] == "cycle_end"]
                started = [row["tool_call_id"] for row in events if row["type"] == "tool_start"]
                notice, = (self.root / "notify/new").iterdir()
                headers, _ = envelope(notice)
                notice.unlink()
                # RFC-ASSERT §5.4-13, §5.4-14, §R4-08
                self.assertEqual((result.returncode, result.stdout, len(self.records(self.calls)), started,
                                  self.observation.exists(), cycle["exit_code"], headers.get("Anix-Exit-Code"),
                                  headers.get("Anix-In-Reply-To")),
                                 (75, b"", 1, ["approval-test"], False, 75, "75", "approval-cycle"),
                                 result.stderr)
                if gate == timeout_gate:
                    marker = self.root / "slow-policy-pid"
                    # RFC-ASSERT §5.4-14
                    self.assertTrue(marker.exists() and not self.policy_is_running(marker))

    # RFC §6.1-12 — 通过真实 Core 核对已退出裁决器的三种结果是否进入预期工具链、Provider 和通知。
    # RFC §R4-09 — 对比已关闭诊断管道、助手保留 stdout、助手保留 stderr。裁决超时不能取决于助手退出。
    def test_completed_decider_does_not_wait_for_inherited_diagnostic_handles(self):
        fixture = Path(__file__).resolve().parents[1] / "fixtures/approval_decider.py"
        decider = self.root / "approval-decider"
        decider.write_text(f"#!{sys.executable}\n" + fixture.read_text())
        decider.chmod(0o700)
        command = "candidate with UTF-8 参数"
        approved_call = {"args": ["prefix value", "-c", command], "cwd": str(self.root)}
        gate_abort = (75, b"", 1, None, [], "75")
        outcomes = {0: (0, b"provider finished", 2, approved_call, ["wrapped peer ran"], "0"),
                    1: (0, b"provider finished", 2, None, ["fixture policy refused"], "0"),
                    2: gate_abort}
        for stream in ("closed", "stdout", "stderr"):
            for verdict in (0, 1, 2):
                with self.subTest(stream=stream, verdict=verdict):
                    for path in (self.wal, self.calls, self.observation):
                        path.unlink(missing_ok=True)
                    label = f"{stream}-{verdict}"
                    marker, release = (self.root / f"{label}.pid", self.root / f"{label}.release")
                    env = dict(self.env, FIXTURE_STREAM=stream, FIXTURE_VERDICT=str(verdict),
                               FIXTURE_PID=str(marker), FIXTURE_RELEASE=str(release))
                    self.prepare_core_approval(command, "--mode", "ask", "--decider", decider, "--decider-timeout", "2")
                    before_release, code, stdout, stderr = self.run_with_retained_decider_pipe(env, marker, release)
                    calls = self.records(self.calls)
                    reply_lines = [row["text"].splitlines()[-1] for row in calls[-1]["ir"] if row.get("role") == "tool"]
                    wrapped = json.loads(self.observation.read_text()) if self.observation.exists() else None
                    notice, = (self.root / "notify/new").iterdir()
                    headers, _ = envelope(notice)
                    notice.unlink()
                    # Until §R4 specifies the missing EOF policy, permit an explicit Core gate abort as well.
                    allowed = [outcomes[verdict]] if stream == "closed" else [outcomes[verdict], gate_abort]
                    # RFC-ASSERT §6.1-12
                    self.assertIn((code, stdout, len(calls), wrapped, reply_lines, headers.get("Anix-Exit-Code")),
                                  allowed, stderr)
                    # RFC-ASSERT §R4-09
                    self.assertEqual(before_release, code, f"Core exited only after the {stream} helper was released")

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

    # RFC §6.1-15 — 真实 Core 调用审批包装链；放行时比对下游收到的完整 argv，拒绝时核对模型收到的诊断。
    # RFC §R4-10 — 仅配置「git status」。ask、deny 对它和带 --short 的变体均放行，对同首词 git log 均拒绝。
    def test_two_word_allowlist_matches_the_configured_subcommand_in_ask_and_deny(self):
        decider = self.root / "deny-unlisted"
        decider.write_text("#!/bin/sh\ncat > decision-input\nprintf 'fixture denied'\nexit 1\n")
        decider.chmod(0o700)
        decision = self.root / "decision-input"
        for mode in ("ask", "deny"):
            for command in ("git status", "git status --short", "git log"):
                with self.subTest(mode=mode, command=command):
                    self.observation.unlink(missing_ok=True)
                    decision.unlink(missing_ok=True)
                    gate = ["--mode", mode, "--safe-cmd", "git status"]
                    if mode == "ask":
                        gate += ["--decider", str(decider)]
                    reply = self.through_core(command, *gate)
                    allowed = command != "git log"
                    expected_args = ["prefix value", "-c", command]
                    args = json.loads(self.observation.read_text())["args"] if self.observation.exists() else None
                    header, body = reply["text"].split("\n", 1)
                    # RFC-ASSERT §6.1-15
                    self.assertEqual((args, header, "wrapped peer ran" in body, "denied" in body.lower()),
                                     (expected_args if allowed else None,
                                      f'[t{reply["turn_id"]}] exit={0 if allowed else 126}', allowed, not allowed))
                    consulted = json.loads(decision.read_bytes())["cmd"] if decision.exists() else None
                    # RFC-ASSERT §R4-10
                    self.assertEqual((self.observation.exists(), consulted),
                                     (allowed, command if mode == "ask" and not allowed else None))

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
                ("decider-tty", "candidate 信息", 2, False, 75, b"tty")):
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
                # The wrapper identifies the missing terminal on stderr. Its
                # diagnostic spelling can vary between POSIX implementations.
                diagnostic = marker in (result.stderr.lower() if name == "decider-tty" else result.stdout + result.stderr)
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
