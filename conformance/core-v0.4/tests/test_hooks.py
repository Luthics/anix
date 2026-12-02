"""Exercise declarative config selection and the protocol boundary of external hooks."""
import fcntl
import json
import signal
import socket
import subprocess
import sys
import time
from itertools import product

from offline_app import OfflineApp
from test_history import text_frames, tool_frames
from test_maildir import envelope


class Hooks(OfflineApp):
    def install(self, stage, name, program, *, shell=False):
        folder = self.root / "hooks" / stage
        folder.mkdir(mode=0o700, parents=True, exist_ok=True)
        hook = folder / name
        hook.write_text(("#!/bin/sh\n" if shell else f"#!{sys.executable}\n") + program)
        hook.chmod(0o700)
        return hook

    # RFC §5.3-21 — 三种外部钩子分别在读完请求后握手。Core 收到 SIGTERM 时须转发给活跃钩子并完成清理。
    # RFC §5.3-22 — 钩子阶段中断后使用 143、投递关联通知，并允许独立进程重新锁定 WAL。
    def test_sigterm_cancels_an_active_hook_and_releases_the_wal(self):
        self.script({"shell": "/bin/sh"})
        self.success("-q", "-c", self.wal, "--no-compact", args=("earlier turn",))
        prefix = self.wal.read_bytes()
        marker = self.root / "hook-saw-term"
        socket_path = self.root / "hook.sock"
        (self.root / "responses.json").write_text(json.dumps([tool_frames("printf tool-ran", "hook-test")]))
        for stage in ("pre-context.d", "pre-tool.d", "post-tool.d"):
            with self.subTest(stage=stage):
                current = self.root / f"{stage}.wal"
                if stage != "pre-context.d":
                    current.write_bytes(prefix)
                exit_mail = self.root / f"{stage}.notify"
                marker.unlink(missing_ok=True)
                socket_path.unlink(missing_ok=True)
                hook = self.install(stage, "10-signal", f"IS_CONTEXT = {stage == 'pre-context.d'!r}\n" + '''
from pathlib import Path
import signal
import socket
import sys

def stop(*args):
    Path("hook-saw-term").touch()
    sys.exit(0)

signal.signal(signal.SIGTERM, stop)
request = sys.stdin.buffer.read()
with socket.socket(socket.AF_UNIX) as peer:
    peer.connect("hook.sock")
    peer.sendall(b"ready")
    peer.recv(1)
if IS_CONTEXT:
    sys.stdout.buffer.write(request)
''')
                self.calls.unlink(missing_ok=True)
                try:
                    with socket.socket(socket.AF_UNIX) as listener:
                        listener.bind(str(socket_path))
                        listener.listen()
                        listener.settimeout(6)
                        argv = [self.binary, "-q", "-c", current, "--no-compact", "--notify", exit_mail,
                                "--notify-id", stage, self.agent, "--", "interrupt at active hook"]
                        with subprocess.Popen(argv, env=self.env, cwd=self.root, stdin=subprocess.DEVNULL,
                                              stdout=subprocess.PIPE, stderr=subprocess.PIPE) as core:
                            try:
                                peer, _ = listener.accept()
                                with peer, peer.makefile("rb") as stream:
                                    peer.settimeout(6)
                                    self.assertEqual(stream.read(5), b"ready")
                                    core.send_signal(signal.SIGTERM)
                                    completed = True
                                    try:
                                        stdout, stderr = core.communicate(timeout=4.5)
                                    except subprocess.TimeoutExpired:
                                        completed = False
                                        # Release a stranded fixture so its parent can exit and be reaped.
                                        peer.sendall(b"G")
                                        stdout, stderr = core.communicate(timeout=6)
                            finally:
                                if core.poll() is None:
                                    core.kill()
                                    core.communicate(timeout=5)
                finally:
                    hook.unlink()
                notices = [envelope(path)[0] for path in (exit_mail / "new").glob("*")]
                lock_released = True
                if current.exists():
                    with current.open("rb") as handle:
                        try:
                            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        except BlockingIOError:
                            lock_released = False
                # RFC-ASSERT §5.3-22
                self.assertEqual((core.returncode, stdout, lock_released,
                                  [(h["Anix-Exit-Code"], h["Anix-In-Reply-To"]) for h in notices]),
                                 (143, b"", True, [("143", stage)]), stderr)
                # RFC-ASSERT §5.3-21
                self.assertEqual((completed, marker.exists()), (True, True), (stage, stderr))

    # RFC §7.1-01 — 实际加载 HOME、XDG_CONFIG_HOME、ANIX_CONFIG 和 --config 所选配置；忽略 cwd 的 .anix 文件。
    # RFC §3.1-03 — 用四个不同模型名区分缺省、环境和 CLI 指定的独立配置来源。
    def test_config_selection_observed_at_driver(self):
        base = self.config.read_text()
        home = self.root / ".config/anix/config.toml"
        xdg = self.root / "xdg/anix/config.toml"
        specified = self.root / "cli.toml"
        project = self.root / ".anix/config.toml"
        for path, name in ((home, "home"), (xdg, "xdg"), (specified, "cli"), (project, "unexpected")):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(base.replace("config-model", name))
            path.chmod(0o600)
        self.env.pop("ANIX_CONFIG")
        for env, cli, expected in [({}, [], "home"), ({"XDG_CONFIG_HOME": str(xdg.parent.parent)}, [], "xdg"),
                                   ({"ANIX_CONFIG": str(self.config)}, [], "config-model"),
                                   ({}, ["--config", specified], "cli")]:
            with self.subTest(expected=expected):
                self.env.update(env)
                self.success(*cli)
                # RFC-ASSERT §7.1-01, §3.1-03
                self.assertEqual(self.records(self.calls)[0]["model"], expected)

    # RFC §3.4-29 — cwd、本地 Agent 旁及各级祖先均有可解析的 .anix/config.toml。HOME 或 CLI 各只选一份配置。
    # RFC §1.4-03 — v0.4 不沿目录树自动载入配置；同一路径需要显式 --config 才能生效。
    def test_core_config_ignores_project_ancestors_until_explicitly_selected(self):
        base = self.config.read_text()
        project = self.root / "project"
        cwd = project / "inner" / "work"
        cwd.mkdir(parents=True)
        for directory in (self.root, project, cwd.parent, cwd, self.agent.parent):
            config = directory / ".anix/config.toml"
            config.parent.mkdir()
            config.write_text(base.replace("config-model", f"project-{directory.name}"))
            config.chmod(0o600)
        home = self.root / ".config/anix/config.toml"
        home.parent.mkdir(parents=True)
        home.write_text(base.replace("config-model", "home-only"))
        home.chmod(0o600)
        self.env.pop("ANIX_CONFIG")

        for options, model in (([], "home-only"), (["--config", "../.anix/config.toml"], "project-inner")):
            with self.subTest(options=options):
                self.success(*options, cwd=cwd)
                call, = self.records(cwd / self.calls.name)
                # RFC-ASSERT §3.4-29, §1.4-03
                self.assertEqual(call["model"], model)

    # RFC §7.2-11 — 默认用所选 config.toml 的同级 hooks；ANIX_HOOKS_DIR 覆盖该目录，两个钩子只执行其一。
    # RFC §3.4-18 — cwd、所选显式配置与环境显式目录三处各放一份钩子，根据 Provider 所见系统提示确定来源。
    def test_hook_root_follows_selected_config_until_environment_overrides(self):
        other_config = self.root / "selected/config.toml"
        default_dir = other_config.parent / "hooks"
        explicit_dir = self.root / "override-hooks"
        for directory, mark in ((self.root / "hooks", "cwd"), (default_dir, "selected"), (explicit_dir, "override")):
            stage = directory / "pre-context.d"
            stage.mkdir(parents=True)
            (stage / "00-posix-runtime").touch()
            hook = stage / "10-label"
            hook.write_text("#!" + sys.executable + "\n" +
                            "import json, sys\n"
                            "for line in sys.stdin:\n"
                            "    row = json.loads(line)\n"
                            f"    if row.get('role') == 'system': row['text'] += '|{mark}'\n"
                            "    print(json.dumps(row))\n")
            hook.chmod(0o700)
        other_config.write_text(self.config.read_text())
        other_config.chmod(0o600)
        for env_path, expected in [(None, "selected"), (explicit_dir, "override")]:
            with self.subTest(path=env_path):
                if env_path is not None:
                    self.env["ANIX_HOOKS_DIR"] = str(env_path)
                self.success("--config", other_config)
                ir = self.records(self.calls)[0]["ir"]
                # RFC-ASSERT §7.2-11, §3.4-18
                self.assertEqual([row["text"] for row in ir if row.get("role") == "system"], [f"prompt|{expected}"])

    # RFC §7.1-02 — 分别在根、defaults、providers、compact、sandbox 插入一个未定义键，每次要求退出 2。
    def test_config_unknown_keys_are_rejected_at_each_schema_level(self):
        base = self.config.read_text()
        for phase in ("root", "defaults", "providers.first", "compact", "sandbox"):
            with self.subTest(phase=phase):
                if phase == "root":
                    raw = 'typo="x"\n' + base
                elif phase in ("defaults", "providers.first"):
                    raw = base.replace(f"[{phase}]\n", f'[{phase}]\ntypo="x"\n')
                else:
                    raw = base + f'\n[{phase}]\ntypo="x"\n'
                self.config.write_text(raw)
                result = self.invoke("-c", self.wal)
                # RFC-ASSERT §7.1-02
                self.assertEqual((result.returncode, bool(result.stderr), self.wal.exists(), self.calls.exists()),
                                 (2, True, False, False))

        # #29 / #56 的历史 TOML 键现已退出 Core 配置。逐个核对具体键名和
        # 退出码，避免把解析失败误判为已经验证了 Shell 对超时上限的裁剪。
        for key in ("msh_timeout_sec", "max_msh_timeout_sec"):
            with self.subTest(retired=key):
                self.config.write_text(base.replace("[defaults]\n", f"[defaults]\n{key}=2\n"))
                result = self.invoke("-c", self.wal)
                # RFC-ASSERT §7.1-02
                self.assertEqual((result.returncode, key.encode() in result.stderr, self.wal.exists(), self.calls.exists()),
                                 (2, True, False, False), result.stderr)

    # RFC §4.4-01 — 默认系统契约、外部同名替换、0 字节和 /dev/null 屏蔽逐一进入实际 Provider 请求。
    # RFC §7.2-01 — 逆序创建两个 hook，最终系统消息仍按 ASCII 顺序变换，未设置 +x 的同级文件被忽略。
    # RFC §8.3-01 — 每个成功 hook 读上一阶段的 Canonical IR 并将自己的输出传到下一阶段。
    def test_pre_context_order_and_builtin_override_or_masks(self):
        transform = '''import json, sys
from pathlib import Path
for line in sys.stdin.buffer:
    record = json.loads(line)
    if record.get("role") == "system":
        record["text"] += "|" + Path(sys.argv[0]).name
    print(json.dumps(record))
'''
        for name in ("30-last", "10-first"):
            self.install("pre-context.d", name, transform)
        ignored = self.install("pre-context.d", "20-disabled", "exit 1", shell=True)
        ignored.chmod(0o600)
        builtin = ignored.parent / "00-posix-runtime"
        for mode in ("builtin", "external", "empty", "devnull"):
            with self.subTest(mode=mode):
                if mode == "external":
                    self.install("pre-context.d", builtin.name, transform)
                elif mode == "empty":
                    builtin.write_bytes(b"")
                elif mode == "devnull":
                    builtin.unlink()
                    builtin.symlink_to("/dev/null")
                self.success()
                ir = self.records(self.calls)[0]["ir"]
                system, = [r["text"] for r in ir if r.get("role") == "system"]
                if mode == "builtin":
                    # RFC-ASSERT §4.4-01
                    self.assertIn("<posix_runtime>", system)
                else:
                    # RFC-ASSERT §4.4-01
                    self.assertEqual(system, "prompt" + ("|00-posix-runtime" if mode == "external" else "")
                                     + "|10-first|30-last")
                # RFC-ASSERT §7.2-01, §8.3-01
                self.assertEqual((system.endswith("|10-first|30-last"), "20-disabled" in system), (True, False))

    # RFC §4.4-02 — 逐一检查合法的 output、shell、stderr 组合。比对模型收到的契约、实际 tools 和 fd 1。
    # RFC §4.1-04 — 不经 PTY，从实际 fd 1 读取最终回复、工具原始载荷或零字节。
    def test_posix_runtime_contract_matches_the_active_shell_and_output_modes(self):
        output_shell = [("reply", "none"), ("reply", "/bin/sh"), ("explicit", "/bin/sh"),
                        ("none", "none"), ("none", "/bin/sh")]
        expected_stdout = {"explicit": b"raw-payload", "reply": b"final answer", "none": b""}
        tool_name = "fixture_tool-2"
        for (output, shell), stderr in product(output_shell, ("auto", "explicit")):
            with self.subTest(output=output, shell=shell, stderr=stderr):
                shell_enabled = shell != "none"
                self.script({"output": output, "shell": shell, "stderr": stderr, "tool_name": tool_name})
                frames = [text_frames("final answer")]
                if shell_enabled:
                    command = 'printf raw-payload > "$ANIX_OUT"' if output == "explicit" else ":"
                    invocation = tool_frames(command, "contract-tool")
                    invocation[0]["name"] = tool_name
                    frames.insert(0, invocation)
                (self.root / "responses.json").write_text(json.dumps(frames))
                result = self.success()
                requests = self.records(self.calls)
                # RFC-ASSERT §4.1-04
                self.assertEqual((result.stdout, len(requests)), (expected_stdout[output], len(frames)))
                system, = [row["text"] for row in requests[0]["ir"] if row.get("role") == "system"]
                _, opened, tail = system.partition("<posix_runtime>")
                contract, closed, prompt = tail.partition("</posix_runtime>")
                stderr_matches = f"stderr={stderr}" in contract if shell_enabled else True
                channels = tuple(name in contract for name in ("$ANIX_OUT", "$ANIX_ERR", "$ANIX_CTL"))
                tools = [tool["name"] for tool in requests[0]["ir"][0]["tools"]]
                completed_tools = [(row["tool_call_id"], row["exit_code"]) for row in self.records(self.trace)
                                   if row["type"] == "tool_end"]
                # RFC-ASSERT §4.4-02
                self.assertEqual((opened, closed, prompt.strip(), f"output={output}" in contract,
                                  "fd 1" in contract, stderr_matches, tool_name in contract,
                                  channels, "write-only" in contract, "$ANIX_INBOX" in contract,
                                  tools, completed_tools),
                                 ("<posix_runtime>", "</posix_runtime>", "prompt", True, True,
                                  True, shell_enabled, (shell_enabled,) * 3, shell_enabled, False,
                                  [tool_name] if shell_enabled else [],
                                  [("contract-tool", 0)] if shell_enabled else []), contract)

    # RFC §8.3-02 — 一个 hook 返回非零时，后续 hook 与 Provider 都不运行，父进程退出 1。
    # RFC §8.1-02 — 格式非法或不满足 IR 约束的 hook 输出不得交给 Provider。
    def test_pre_context_failure_and_invalid_ir_stop_dispatch(self):
        self.install("pre-context.d", "20-later", ": > later-ran\ncat\n", shell=True)
        change = '''import json, sys
records = [json.loads(line) for line in sys.stdin.buffer]
'''
        broken = {
            "nonzero": "exit 9",
            "no-header": 'print(json.dumps(records[1]))',
            "missing-messages": 'print(json.dumps(records[0]))',
            "turn-order": 'records += [{"role":"user","turn_id":4,"text":"A"},'
                          '{"role":"user","turn_id":3,"text":"B"}]\nfor row in records: print(json.dumps(row))',
            "tool-open": 'records += [{"role":"assistant","turn_id":1,"tool_calls":'
                         '[{"id":"test","name":"shell","arguments":{"cmd":":"}}]}]\n'
                         'for row in records: print(json.dumps(row))',
        }
        for case, script in broken.items():
            with self.subTest(case=case):
                self.install("pre-context.d", "10-change", script if case == "nonzero" else change + script,
                             shell=case == "nonzero")
                later = self.root / "later-ran"
                later.unlink(missing_ok=True)
                r = self.invoke()
                if case == "nonzero":
                    # RFC-ASSERT §8.3-02
                    self.assertEqual((r.returncode, later.exists(), self.calls.exists()), (1, False, False))
                elif case == "missing-messages":
                    # §8.1 applies at dispatch: the initial CLI input can populate an empty hook result.
                    calls = self.records(self.calls) if self.calls.exists() else []
                    # RFC-ASSERT §8.1-02
                    self.assertTrue(all(len(c["ir"]) > 1 and c["ir"][0]["type"] == "header" for c in calls)
                                    and (bool(calls) or r.returncode != 0))
                else:
                    # RFC-ASSERT §8.1-02
                    self.assertEqual((r.returncode != 0, self.calls.exists()), (True, False))

    def prepare_tool(self, cmd):
        self.script({"shell": "/bin/sh"})
        frames = [[{"type": "tool_call", "id": "t1", "name": "shell", "arguments": {"cmd": cmd}},
                   {"type": "done", "finish_reason": "tool_calls"}],
                  [{"type": "text_delta", "text": "final"}, {"type": "done", "finish_reason": "stop"}]]
        (self.root / "responses.json").write_text(json.dumps(frames))

    # RFC §7.2-02 — 读取 pre-tool 钩子的 JSON 单行与环境字段，再由 stdout 改写为另一个无副作用的命令。
    # RFC §7.2-03 — post-tool 读取改写命令的状态和实际输出，返回的文本包装进 tool 消息。
    def test_pre_and_post_tool_json_env_rewrite_and_feedback(self):
        observe = '''import json, os, sys
from pathlib import Path
wire = sys.stdin.buffer.read()
env = {k: os.environ.get(k) for k in ("ANIX_HOOK_EVENT", "ANIX_TOOL_CMD", "ANIX_TURN_ID", "ANIX_MODEL",
                                       "ANIX_PROVIDER", "ANIX_SESSION_ID", "ANIX_WAL", "ANIX_TOOL_EXIT")}
Path(env["ANIX_HOOK_EVENT"]).write_text(json.dumps([wire.decode(), env]))
'''
        self.install("pre-tool.d", "10-rewrite", observe + 'print("printf rewritten")')
        self.install("post-tool.d", "10-feedback", observe + 'print("feedback-text")')
        self.prepare_tool("printf original")
        self.success("-c", self.wal)
        for stage, cmd in (("pre_tool", "printf original"), ("post_tool", "printf rewritten")):
            with self.subTest(stage=stage):
                wire, env = json.loads((self.root / stage).read_bytes())
                frame = json.loads(wire)
                # RFC-ASSERT §7.2-02, §7.2-03
                self.assertEqual((wire.count("\n"), wire.endswith("\n"), env["ANIX_HOOK_EVENT"], env["ANIX_TOOL_CMD"],
                                  int(env["ANIX_TURN_ID"]), env["ANIX_MODEL"], env["ANIX_PROVIDER"],
                                  env["ANIX_SESSION_ID"], env["ANIX_WAL"]),
                                 (1, True, stage, cmd, frame["turn_id"], "config-model", "first",
                                  self.records(self.wal)[0]["session_id"], str(self.wal)))
                if stage == "post_tool":
                    # RFC-ASSERT §7.2-03
                    self.assertEqual((env["ANIX_TOOL_EXIT"], frame["exit_code"], frame["output"].strip()),
                                     ("0", 0, "rewritten"))
        tool, = [r for r in self.records(self.calls)[-1]["ir"] if r.get("role") == "tool"]
        # RFC-ASSERT §7.2-03
        self.assertEqual(("<hook_feedback" in tool["text"], "feedback-text" in tool["text"],
                          "rewritten" in tool["text"]), (True, True, True))

    # RFC §7.2-04 — pre-tool 的软拒绝将 126 交回模型，75、其他非零或超时则中止；四种情况均不执行命令。
    # RFC §7.2-05 — post-tool 非零或超时保留已完成的工具结果，产生 warning，允许下一次推理。
    def test_tool_hook_status_and_timeout_boundaries(self):
        self.env["ANIX_HOOK_TIMEOUT_SEC"] = "1"
        marker = self.root / "tool-ran"
        for stage, script, expected in [("pre", "exit 126", 0), ("pre", "exit 75", 75), ("pre", "exit 4", 75),
                                        ("pre", "exec sleep 4", 75), ("post", "exit 4", 0),
                                        ("post", "exec sleep 4", 0)]:
            with self.subTest(stage=stage, script=script):
                hook = self.install(f"{stage}-tool.d", "10-result", script, shell=True)
                try:
                    marker.unlink(missing_ok=True)
                    self.prepare_tool(": > tool-ran; printf kept")
                    r = self.invoke()
                    calls = self.records(self.calls)
                    if stage == "pre":
                        # RFC-ASSERT §7.2-04
                        self.assertEqual((r.returncode, marker.exists(), len(calls)), (expected, False, 2 if not expected else 1))
                        if expected == 0:
                            tool, = [row for row in calls[-1]["ir"] if row.get("role") == "tool"]
                            # RFC-ASSERT §7.2-04
                            self.assertIn("exit=126", tool["text"])
                    else:
                        tool, = [row for row in calls[-1]["ir"] if row.get("role") == "tool"]
                        # RFC-ASSERT §7.2-05
                        self.assertEqual((r.returncode, marker.exists(), "kept" in tool["text"],
                                          "warning" in [e["type"] for e in self.records(self.trace)]),
                                         (0, True, True, True))
                finally:
                    hook.unlink()

    # RFC §7.2-19 — 两个前置钩子均能拒绝首项调用。126 只结束该调用，75 停止整轮推理。
    # RFC §8.1-14 — 软拒绝仍生成对应工具结果，后一项成功结果与拒绝结果成对落盘并可复用。
    def test_pre_tool_denial_and_abort_control_remaining_calls_and_wal(self):
        self.script({"shell": "/bin/sh"})
        self.success("-q", "-c", self.wal, args=("seed",))
        prefix = self.wal.read_bytes()
        hook_log = self.root / "pre-gates"
        shell_log = self.root / "shell-ran"
        post_log = self.root / "post-ran"
        rejected = "printf blocked >> shell-ran"
        allowed = "printf allowed >> shell-ran; printf tool-result"
        gates = '''import json, os, sys
from pathlib import Path
cmd = json.load(sys.stdin)["cmd"]
with Path("pre-gates").open("a") as log:
    print(cmd, file=log)
if cmd.startswith("printf blocked"):
    print("fixture denied")
    sys.exit(int(os.environ["FIXTURE_GATE_STATUS"]))
'''
        self.install("pre-tool.d", "20-gate", gates)
        self.install("pre-tool.d", "10-gate", gates)
        self.install("post-tool.d", "00-observe", 'printf "%s\\n" "$ANIX_TOOL_CMD" >> post-ran', shell=True)
        response_path = self.root / "responses.json"
        initial_tools = [tool_frames(rejected, "denied")[0], *tool_frames(allowed, "allowed")]

        for code in (126, 75):
            with self.subTest(gate_status=code):
                self.wal.write_bytes(prefix)
                for path in (hook_log, shell_log, post_log):
                    path.unlink(missing_ok=True)
                self.env["FIXTURE_GATE_STATUS"] = str(code)
                response_path.write_text(json.dumps([initial_tools, text_frames("after tools")]))
                result = self.invoke("-q", "-c", self.wal, "--no-compact", args=("batch",))
                calls = self.records(self.calls)
                observed = (result.returncode, result.stdout, len(calls), hook_log.read_text().splitlines(),
                            shell_log.read_bytes() if shell_log.exists() else None,
                            post_log.read_text().splitlines() if post_log.exists() else [])
                # RFC-ASSERT §7.2-19
                self.assertEqual(observed, (0, b"after tools", 2, [rejected, allowed, allowed], b"allowed", [allowed])
                                 if code == 126 else (75, b"", 1, [rejected], None, []), result.stderr)
                stored = [row for row in self.records(self.wal) if row.get("role") == "tool"]
                if code == 126:
                    results = [row for row in calls[-1]["ir"] if row.get("role") == "tool"]
                    response_path.write_text(json.dumps([text_frames("resumed")]))
                    saved = self.wal.read_bytes()
                    self.success("-q", "-c", self.wal, "--no-compact", args=("resume",))
                    replayed = [row for row in self.records(self.calls)[0]["ir"] if row.get("role") == "tool"]
                    # RFC-ASSERT §8.1-14
                    self.assertEqual(([(row["tool_call_id"], row.get("is_error", False), row["text"].splitlines()[-1])
                                       for row in results], [row["text"] for row in stored], replayed,
                                      self.wal.read_bytes().startswith(saved)),
                                     ([("denied", True, "fixture denied"), ("allowed", False, "tool-result")],
                                      [row["text"] for row in results], results, True))
                else:
                    # RFC-ASSERT §7.2-19
                    self.assertEqual(stored, [])

    # RFC §7.2-20 — 一个后置钩子失败时，其余钩子仍观察真实退出码与工具输出，失败输出只用于 warning。
    # RFC §6.1-14 — 有反馈的工具结果保留真实退出状态，Provider 读取的结果与 WAL 中的持久化正文一致。
    def test_post_tool_failure_keeps_other_feedback_and_original_tool_result(self):
        self.prepare_tool("printf original-output; exit 7")
        observer = '''import json, os, sys
from pathlib import Path
frame = json.load(sys.stdin)
Path(LABEL + ".json").write_text(json.dumps([frame["exit_code"], frame["output"], os.environ["ANIX_TOOL_EXIT"]]))
print(LABEL)
sys.exit(STATUS)
'''
        for name, label, status in (("30-last", "last-note", 0), ("20-broken", "failed-note", 4),
                                    ("10-first", "first-note", 0)):
            self.install("post-tool.d", name, f"LABEL = {label!r}\nSTATUS = {status}\n" + observer)
        self.success("-q", "-c", self.wal)
        tool, = [row for row in self.records(self.calls)[-1]["ir"] if row.get("role") == "tool"]
        stored, = [row for row in self.records(self.wal) if row.get("role") == "tool"]
        warnings = [row["message"] for row in self.records(self.trace) if row["type"] == "warning"]
        inputs = [json.loads((self.root / f"{label}.json").read_bytes())
                  for label in ("first-note", "failed-note", "last-note")]
        # RFC-ASSERT §7.2-20
        self.assertEqual([(status, "original-output" in output, env_code) for status, output, env_code in inputs],
                         [(7, True, "7")] * 3)
        feedback = tool["text"].splitlines()
        # RFC-ASSERT §7.2-20
        self.assertEqual((feedback.count("first-note"), feedback.count("last-note"), feedback.count("failed-note"),
                          sum("20-broken" in warning and "failed-note" in warning for warning in warnings)),
                         (1, 1, 0, 1))
        # RFC-ASSERT §6.1-14
        self.assertEqual((feedback[:2], tool["text"], tool["tool_call_id"]),
                         ([f'[t{tool["turn_id"]}] exit=7', "original-output"], stored["text"], stored["tool_call_id"]))

    # RFC §7.2-21 — 配置的期限约束整个工具钩子。辅助进程持有 stdout 或 stderr 时也必须按时应用该阶段的超时策略。
    def test_tool_hook_timeout_does_not_wait_for_inherited_output_handles(self):
        self.env["ANIX_HOOK_TIMEOUT_SEC"] = "1"
        socket_path = self.root / "hook-pipe.sock"
        helper = self.root / "hold-pipe.py"
        helper.write_text('''import os, socket, sys
with open(os.devnull, "wb") as discard:
    for name, fd in (("stdout", 1), ("stderr", 2)):
        if sys.argv[1] != name:
            os.dup2(discard.fileno(), fd)
with socket.socket(socket.AF_UNIX) as peer:
    peer.settimeout(12)
    peer.connect("hook-pipe.sock")
    peer.recv(1)
''')
        marker = self.root / "tool-ran"
        for stage, stream in product(("pre", "post"), ("closed", "stdout", "stderr")):
            with self.subTest(stage=stage, inherited=stream):
                self.prepare_tool(": > tool-ran; printf shell-result")
                for path in (marker, self.calls, self.wal, socket_path):
                    path.unlink(missing_ok=True)
                hook = self.install(f"{stage}-tool.d", "10-timeout", f"STREAM = {stream!r}\n" + '''
import subprocess, sys, time
sys.stdin.buffer.read()
subprocess.Popen([sys.executable, "hold-pipe.py", STREAM], stdin=subprocess.DEVNULL)
time.sleep(20)
''')
                try:
                    with socket.socket(socket.AF_UNIX) as listener, self.trace.open("wb") as trace:
                        listener.bind(str(socket_path))
                        listener.listen()
                        listener.settimeout(6)
                        argv = [self.binary, "-q", "-c", self.wal, f"--trace-fd={trace.fileno()}", self.agent, "--", "input"]
                        with subprocess.Popen(argv, cwd=self.root, env=self.env, pass_fds=(trace.fileno(),),
                                              stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as core:
                            try:
                                peer, _ = listener.accept()
                                with peer:
                                    try:
                                        stdout, stderr = core.communicate(timeout=3)
                                        before_release = True
                                    except subprocess.TimeoutExpired:
                                        before_release = False
                                if not before_release:
                                    stdout, stderr = core.communicate(timeout=6)
                            finally:
                                if core.poll() is None:
                                    core.kill()
                                    core.communicate(timeout=5)
                finally:
                    hook.unlink()
                pre = stage == "pre"
                warnings = [row["message"] for row in self.records(self.trace) if row["type"] == "warning"]
                noted = b"timed out" in stderr if pre else any("timed out" in message for message in warnings)
                # RFC-ASSERT §7.2-21
                self.assertEqual((core.returncode, stdout, marker.exists(), len(self.records(self.calls)), noted),
                                 (75, b"", False, 1, True) if pre else (0, b"final", True, 2, True), (stderr, warnings))
                # RFC-ASSERT §7.2-21
                self.assertTrue(before_release, f"{stage}-tool timeout remained blocked while a helper held {stream}")

    # RFC §7.2-18 — 前后置钩子都运行真实阻塞程序。省略覆盖变量时必须耗尽默认十秒并停止该钩子。
    def test_tool_hooks_use_the_default_ten_second_deadline(self):
        self.prepare_tool(": > shell-completed; printf shell-output")
        shell_marker = self.root / "shell-completed"
        entered = self.root / "hook-entered"
        completed = self.root / "hook-completed"
        for stage in ("pre", "post"):
            with self.subTest(stage=stage):
                shell_marker.unlink(missing_ok=True)
                entered.unlink(missing_ok=True)
                hook = self.install(f"{stage}-tool.d", "10-deadline", """import time
from itertools import product
from pathlib import Path
Path("hook-entered").touch()
time.sleep(24)
Path("hook-completed").touch()
""")
                try:
                    start = time.monotonic()
                    result = self.invoke("-q", timeout=16)
                    elapsed = time.monotonic() - start
                finally:
                    hook.unlink()
                calls = self.records(self.calls)
                warns = [row["message"] for row in self.records(self.trace) if row["type"] == "warning"]
                pre = stage == "pre"
                noted = b"timed out after 10s" in result.stderr if pre else any(
                    "timed out after 10s" in message for message in warns)
                # RFC-ASSERT §7.2-18
                self.assertEqual((entered.exists(), completed.exists(), 9.7 <= elapsed < 15, noted,
                                  result.returncode, shell_marker.exists(), result.stdout, len(calls)),
                                 (True, False, True, True, 75 if pre else 0, not pre, b"" if pre else b"final",
                                  1 if pre else 2), (stage, elapsed, result.stderr, warns))

    # RFC §7.2-07 — 逐一设置普通文件或钩子目录的 group/write、other/write；已拒绝的钩子不得获得执行机会。
    # RFC §7.2-08 — 受检资源由当前用户拥有时，去掉共享写权限即可恢复；拒绝时应向 stderr 诊断并退出 75。
    # RFC §1.4-10 — 权限模式变化就能改变准入结果，使用实际钩子文件及目录检验 POSIX StrictModes。
    def test_hook_file_and_directory_write_permissions_control_admission(self):
        hook = self.install("pre-context.d", "10-observe", ": > hook-ran\ncat\n", shell=True)
        marker = self.root / "hook-ran"
        for fm, dm in ((0o700, 0o700), (0o720, 0o700), (0o702, 0o700), (0o700, 0o720), (0o700, 0o702),
                       (0o755, 0o755)):
            with self.subTest(file=oct(fm), directory=oct(dm)):
                marker.unlink(missing_ok=True)
                hook.chmod(fm)
                hook.parent.chmod(dm)
                r = self.invoke("-q")
                denied = bool((fm | dm) & 0o022)
                # RFC-ASSERT §7.2-07, §7.2-08, §1.4-10
                self.assertEqual((r.returncode, bool(r.stderr), marker.exists(), self.calls.exists()),
                                 (75, True, False, False) if denied else (0, False, True, True))

    # RFC §7.2-09 — 对自定义 Provider 和外部摘要器使用相同权限门禁，拒绝后不执行受检外部程序。
    def test_custom_provider_and_compactor_require_private_write_permissions(self):
        driver = self.root / "first"
        driver.chmod(0o722)
        r = self.invoke("-q")
        # RFC-ASSERT §7.2-09
        self.assertEqual((r.returncode, bool(r.stderr), self.calls.exists()), (75, True, False))
        driver.chmod(0o700)
        compact = self.root / "summary-helper"
        compact.write_text("#!/bin/sh\ncat > summary-input\nprintf summary\n")
        compact.chmod(0o722)
        self.configure(extra=f'[compact]\nbin="{compact}"')
        r = self.invoke("-q", "--compact-threshold", "1")
        # RFC-ASSERT §7.2-09
        self.assertEqual((r.returncode, bool(r.stderr), (self.root / "summary-input").exists(), self.calls.exists()),
                         (75, True, False, False))

    # RFC §7.2-10 — 用 32 KiB 前后各一字节及跨 UTF-8 边界的工具输出，验证 post-tool JSON 中的字节上限。
    def test_post_tool_output_limit_is_measured_in_utf8_bytes(self):
        hook_input = self.root / "hook-payload"
        self.install("post-tool.d", "10-capture", "cat > hook-payload\n", shell=True)
        self.prepare_tool("cat tool-text")
        cap = 32 * 1024
        for text in ("x" * (cap - 1), "x" * cap, "x" * (cap + 1), "字" * (cap // 3 + 1)):
            with self.subTest(size=len(text.encode()), unit=text[0]):
                (self.root / "tool-text").write_text(text)
                self.success()
                observed = json.loads(hook_input.read_bytes())["output"].encode()
                wanted = text.encode()[:cap].decode(errors="ignore").encode()
                # RFC-ASSERT §7.2-10
                self.assertEqual(observed, wanted)
