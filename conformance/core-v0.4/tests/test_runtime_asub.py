"""Exercise the shipped asub with real Core processes and offline Providers."""
import json
import os
from pathlib import Path
import re
import shlex
import socket
import stat
import subprocess
import time

from offline_app import OfflineApp
from test_maildir import envelope


COMMON_TRACE = {"v", "ts", "pid", "ppid", "agent", "type"}
SUBAGENT_TRACE = {"tool_start", "subagent_update", "tool_end"}


class RuntimeAsub(OfflineApp):
    def setUp(self):
        super().setUp()
        self.script({"name": "parent-agent", "shell": "/bin/sh"}, prompt="parent fixture")
        self.worker = self.root / "child work"
        self.worker.mkdir()
        self.child_calls = self.worker / self.calls.name
        self.child_agent = self.worker / "子 fixture.agent"
        self.child_agent.write_text('---\nname: child-agent\n---\nchild fixture')
        self.asub = Path(os.environ["ANIX_RFC_BUILD_DIR"]) / "asub"

    def command_for(self, *options):
        return shlex.join([str(self.asub), "--agent", str(self.child_agent), "--cwd", str(self.worker),
                           "--provider", "second", "--model", "child-model", "--shell", "none", *options])

    def respond_with_tool(self, command, *answers):
        call = {"type": "tool_call", "id": "invoke-asub", "name": "shell", "arguments": {"cmd": command}}
        frames = [[call, {"type": "done", "finish_reason": "tool_calls"}]]
        frames.extend([[{"type": "text_delta", "text": answer}, {"type": "done", "finish_reason": "stop"}]
                       for answer in answers])
        (self.root / "responses.json").write_text(json.dumps(frames))

    def tool_result(self, request):
        result, = [row for row in request["ir"] if row.get("role") == "tool"]
        return result

    @staticmethod
    def user_text(rows):
        return [row["text"] for row in rows if row.get("role") == "user"]

    def complete_trace(self):
        # A partially written line has not been published yet.
        return [json.loads(line) for line in self.trace.read_bytes().split(b"\n")[:-1]]

    def wait_for_active_idle(self, parent, timeout=6):
        end = time.monotonic() + timeout
        while time.monotonic() < end and parent.poll() is None:
            events = self.complete_trace()
            if any(row["type"] == "idle" and row.get("active_holds") == 1 for row in events):
                return events
            time.sleep(0.02)
        self.fail(f"parent did not enter idle with an active lease: rc={parent.poll()}")

    # RFC §6.1-05 — 分别经位置参数与管道 stdin 启动真实子进程，父工具结果捕获子输出，父 stdout 交付父回复。
    # RFC §8.4-18 — 参考实现的启动、完成事件处于同一个工具括号内，带公共信封，同一子 PID 可关联。
    def test_asub_sync_captures_position_or_pipe_input_and_reports_lifecycle(self):
        for mode in ("argument", "stdin"):
            with self.subTest(mode=mode):
                run_id = f"sub-{mode}"
                text = f"子任务 {mode} 'λ'"
                command = self.command_for("--id", run_id, text) if mode == "argument" else (
                    shlex.join(["printf", "%s", text]) + " | " + self.command_for("--id", run_id))
                self.respond_with_tool(command, "parent answer")
                self.child_calls.unlink(missing_ok=True)
                self.wal.unlink(missing_ok=True)
                result = self.success("-q", "-c", self.wal)
                child, = self.records(self.child_calls)
                before, after = self.records(self.calls)
                tool = self.tool_result(after)
                # RFC-ASSERT §6.1-05
                self.assertEqual((self.user_text(child["ir"]), child["provider_bin"], child["model"],
                                  child["ir"][0]["meta"]["cwd"], child["ir"][0]["tools"],
                                  before["provider_bin"], tool["tool_call_id"], result.stdout,
                                  "answer" in tool["text"], bool(re.search(r"\[t\d+\] exit=0\b", tool["text"]))),
                                 ([text], "second", "child-model", str(self.worker), [],
                                  "first", "invoke-asub", b"parent answer", True, True))
                trace = [row for row in self.complete_trace() if row["type"] in SUBAGENT_TRACE]
                updates = [row for row in trace if row["type"] == "subagent_update"]
                # RFC-ASSERT §8.4-18
                self.assertEqual(([row["type"] for row in trace],
                                  [row.get("status") for row in updates], [row.get("exit_code") for row in updates],
                                  all(COMMON_TRACE <= row.keys() for row in trace),
                                  {row["id"] for row in updates}, {row["child_agent"] for row in updates},
                                  {row["model"] for row in updates}, {row["is_async"] for row in updates},
                                  len({row["child_pid"] for row in updates}),
                                  any(row.get("type") == "subagent_update" for row in self.records(self.wal))),
                                 (["tool_start", "subagent_update", "subagent_update", "tool_end"],
                                  ["started", "finished"], [None, 0], True, {run_id}, {self.child_agent.name},
                                  {"child-model"}, {False}, 1, False))

    # RFC §6.1-06 — 子 Core 的启动错误仍以实际工具退出码返回父模型，父进程随后能正常交付。
    # RFC §8.4-19 — 真实子进程退出 2 时，参考生命周期的 finished 与父 tool_end 报告同一状态。
    def test_asub_sync_child_startup_error_reaches_parent_tool_result(self):
        self.child_agent.write_text('---\ntool_name: "invalid space"\n---\nchild fixture')
        self.respond_with_tool(self.command_for("--id", "child-error", "will not run"), "recovered")
        result = self.success("-q", "-c", self.wal)
        tool = self.tool_result(self.records(self.calls)[-1])
        # RFC-ASSERT §6.1-06
        self.assertEqual((self.child_calls.exists(), bool(re.search(r"\[t\d+\] exit=2\b", tool["text"])), result.stdout),
                         (False, True, b"recovered"))
        events = self.complete_trace()
        finished, = [row for row in events if row["type"] == "subagent_update" and row.get("status") == "finished"]
        end, = [row for row in events if row["type"] == "tool_end"]
        # RFC-ASSERT §8.4-19
        self.assertEqual((finished["id"], finished.get("exit_code"), end.get("exit_code")), ("child-error", 2, 2))

    # RFC §3.4-21 — 在子进程观察实际被选配置与 Provider；参考工具默认继承显式父启动参数和 Agent。
    # RFC §6.1-05 — 子进程继承的系统提示和工具能力进入其 IR，最终文本经真实 Shell 作为父工具结果。
    def test_asub_defaults_use_the_active_parent_agent_and_selected_configuration(self):
        alternate_driver = self.root / "alternate-second"
        alternate_driver.write_bytes((self.root / "second").read_bytes())
        alternate_driver.chmod(0o700)
        config = self.root / "active config.toml"
        config.write_text(self.config.read_text().replace(str(self.root / "second"), str(alternate_driver)))
        config.chmod(0o600)
        command = shlex.join([str(self.asub), "--cwd", str(self.worker), "inherited session"])
        self.respond_with_tool(command, "parent response")
        self.success("-q", "--config", config, "--provider", "second", "--model", "inherited-model")
        child, = self.records(self.child_calls)
        # RFC-ASSERT §3.4-21
        self.assertEqual((child["provider_bin"], child["model"], self.user_text(child["ir"])),
                         ("alternate-second", "inherited-model", ["inherited session"]))
        systems = [row["text"] for row in child["ir"] if row.get("role") == "system"]
        captured = self.tool_result(self.records(self.calls)[-1])["text"]
        # RFC-ASSERT §6.1-05
        self.assertEqual((len(systems), systems[0].endswith("parent fixture"),
                          [row["name"] for row in child["ir"][0]["tools"]], "answer" in captured),
                         (1, True, ["shell"], True))

    # RFC §5.2-26 — 当前父 WAL 持锁时真实 asub 创建子 WAL，首记录引用本轮已闭合的用户节点。
    # RFC §5.2-27 — 子 Provider 读取被选祖先与当前用户输入，兄弟分支及进行中的工具调用未进入子历史。
    def test_asub_forks_the_latest_closed_leaf_without_reading_sibling_history(self):
        self.success("-q", "-c", self.wal, args=("selected ancestor",))
        chosen = self.records(self.wal)[-1]["id"]
        self.success("-q", "-c", self.wal, args=("excluded sibling",))
        original = self.wal.read_bytes()
        branch = self.worker / "branch context.wal"
        self.respond_with_tool(self.command_for("--fork", "--keep-wal", str(branch), "new child input"), "parent complete")
        self.success("-q", "-c", self.wal, "--leaf", str(chosen), args=("fork this call",))
        parent = self.records(self.wal)
        closed, = [row for row in parent if row.get("role") == "user" and row.get("text") == "fork this call"]
        base, *child_events = self.records(branch)
        check = subprocess.run([self.binary, "fsck", branch], cwd=self.root, env=self.env,
                               input=b"", capture_output=True, timeout=8)
        # RFC-ASSERT §5.2-26
        self.assertEqual((base["type"], base["id"], base["base"], closed["parent_id"], check.returncode,
                          self.wal.read_bytes().startswith(original)),
                         ("branch_base", 1, f'{self.wal}#{closed["id"]}', chosen, 0, True), check.stderr)
        child, = self.records(self.child_calls)
        # RFC-ASSERT §5.2-27
        self.assertEqual((self.user_text(child["ir"]), self.user_text(child_events), self.user_text(parent),
                          any(row.get("tool_calls") or row.get("role") == "tool" for row in child["ir"])),
                         (["selected ancestor", "fork this call", "new child input"], ["new child input"],
                          ["selected ancestor", "excluded sibling", "fork this call"], False))

    # RFC §3.4-20 — 父进程启动时收到伪造的 ANIX_INBOX，Shell 中的 asub 仍无法进入后台模式。
    # RFC §6.1-06 — 缺父 WAL 或真正 inbox 时，工具可观察到退出 2，子 Provider 无请求。
    def test_asub_rejects_missing_parent_wal_or_inbox(self):
        pretend = self.root / "untrusted.wal"
        pretend.write_bytes(b"distinct fixture")
        inbox = self.root / "untrusted-inbox"
        self.env.update(ANIX_WAL=str(pretend), ANIX_INBOX=str(inbox))
        for option in ("--fork", "--async"):
            with self.subTest(option=option):
                self.respond_with_tool(self.command_for(option, "blocked"), "parent complete")
                result = self.success("-q")
                tool = self.tool_result(self.records(self.calls)[-1])
                # RFC-ASSERT §6.1-06
                self.assertEqual((result.stdout, self.child_calls.exists(), "exit=2" in tool["text"],
                                  any(row["type"] == "subagent_update" for row in self.complete_trace())),
                                 (b"parent complete", False, True, False))
                # RFC-ASSERT §3.4-20
                self.assertEqual((pretend.read_bytes(), inbox.exists()), (b"distinct fixture", False))

    # RFC §4.3-33 — 子 Provider 停在套接字屏障时，父进程经过 idle 限期仍活着；收到对应通知后只释放一次。
    # RFC §4.3-34 — 子退出将正文、状态及同一关联 ID 原子交付到真实父 Maildir。
    # RFC §8.4-20 — hold 与 idle 事件以及单次后台任务通知可关联到父 Trace、Provider 轮次和 WAL。
    # RFC §3.1-20 — 队列空且存在活跃租约时跨过空闲期限，收到关联信后才允许退出。
    def test_asub_async_preserves_the_parent_until_the_matching_completion_mail(self):
        driver = self.root / "second"
        shebang, _, provider = driver.read_bytes().partition(b"\n")
        stop_at_provider = b"""import socket
with socket.socket(socket.AF_UNIX) as barrier:
    barrier.settimeout(12)
    barrier.connect("child-barrier")
    barrier.sendall(b"R")
    if barrier.recv(1) != b"G":
        raise SystemExit(1)
"""
        driver.write_bytes(shebang + b"\n" + stop_at_provider + provider)
        job = f"rfc-{self.root.name}"
        private_tmp = self.root / "async logs"
        private_tmp.mkdir(mode=0o700)
        self.env["TMPDIR"] = str(private_tmp)

        def clean_job_logs():
            # Older builds always created the log in /tmp, even with TMPDIR set.
            for path in Path("/tmp").glob(f"anix-{job}-*.log"):
                path.unlink(missing_ok=True)

        self.addCleanup(clean_job_logs)
        self.respond_with_tool(self.command_for("--async", "--timeout", "20", "--id", job, "child task"),
                               "handoff", "processed")
        inbox = self.root / "parent inbox"
        with socket.socket(socket.AF_UNIX) as server, self.trace.open("wb") as trace:
            server.bind(str(self.worker / "child-barrier"))
            server.listen(1)
            server.settimeout(6)
            argv = [self.binary, "-q", "-c", self.wal, "--inbox", inbox, "--idle-timeout", "1",
                    "--inbox-debounce-ms", "0", f"--trace-fd={trace.fileno()}", self.agent, "--", "launch"]
            with subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, pass_fds=(trace.fileno(),)) as parent:
                try:
                    connection, _ = server.accept()
                    with connection:
                        connection.settimeout(6)
                        self.assertEqual(connection.recv(1), b"R")
                        initial = self.wait_for_active_idle(parent)
                        with self.assertRaises(subprocess.TimeoutExpired):
                            parent.wait(timeout=1.25)
                        # RFC-ASSERT §4.3-33, §3.1-20
                        self.assertEqual((parent.poll(), list((inbox / "done").iterdir())), (None, []))
                        connection.sendall(b"G")
                    output, errors = parent.communicate(timeout=10)
                finally:
                    if parent.poll() is None:
                        parent.kill()
                        parent.communicate(timeout=5)
        events = self.complete_trace()
        started, = [row for row in initial if row["type"] == "hold_started"]
        released, = [row for row in events if row["type"] == "hold_released"]
        # RFC-ASSERT §4.3-33, §3.1-20
        self.assertEqual((parent.returncode, started["id"], started["deadline_sec"],
                          released["id"], released.get("reason"), any(row["type"] == "hold_expired" for row in events)),
                         (0, job, 20, job, "in_reply_to", False), errors)
        mail, = (inbox / "done").iterdir()
        headers, body = envelope(mail)
        # RFC-ASSERT §4.3-34
        self.assertEqual((headers["Anix-In-Reply-To"], headers["Anix-Exit-Code"], headers["Anix-From"], body,
                          list((inbox / "new").iterdir())), (job, "0", "child-agent", b"answer", []))
        calls = self.records(self.calls)
        updates = [row for row in initial if row["type"] == "subagent_update"]
        stored, = [node for node in self.records(self.wal) if node.get("message_ids")]
        # RFC-ASSERT §8.4-20
        self.assertEqual(([(row["id"], row["status"], row["is_async"]) for row in updates],
                          [row["active_holds"] for row in events if row["type"] == "idle"], len(calls), output,
                          stored["message_ids"], stored["text"] == self.user_text(calls[-1]["ir"])[-1]),
                         ([(job, "started", True)], [1, 0], 3, b"handoffprocessed",
                          [headers.get("Anix-Message-Id", mail.name)], True))
        captured = self.tool_result(calls[1])["text"]
        candidates = [*private_tmp.iterdir(), *Path("/tmp").glob(f"anix-{job}-*.log")]
        reported = [path for path in candidates if path.is_file() and str(path) in captured]
        self.assertEqual(len(reported), 1, captured)
        log, = reported
        self.assertEqual((log.read_bytes(), stat.S_IMODE(log.stat().st_mode)), (b"answer", 0o600))
