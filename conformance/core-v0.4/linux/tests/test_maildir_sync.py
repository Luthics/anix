"""Observe successful file syncs and renames in the isolated Linux tracee, including their order."""
import json
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
import tempfile
import time
import unittest


SYNC = {"fsync", "fdatasync"}
WRITE = {"write", "writev", "pwrite64", "pwritev", "pwritev2"}
RENAME = {"rename", "renameat", "renameat2"}


class MaildirSync(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.box = self.root / "box"
        self.env = {"HOME": str(self.root), "XDG_RUNTIME_DIR": str(self.root / "run"), "PATH": "/usr/bin:/bin"}

    def trace(self, *args, data=b"", trace_fd=None, timestamps=False):
        with tempfile.TemporaryDirectory(dir=self.root) as logs:
            argv = ["strace", "-ff", "-qq", "-yy", "-s", "16384", "-o", Path(logs) / "syscall",
                    "-e", "trace=%file,%desc"]
            if timestamps:
                # Relative syscall timestamps use a monotonic clock.
                argv.extend(["-r", "-v"])
            options = [] if trace_fd is None else [f"--trace-fd={trace_fd}"]
            argv.extend([os.environ["ANIX_RFC_BINARY"], *options, *args])
            result = subprocess.run(argv, env=self.env, cwd=self.root, input=data, capture_output=True,
                                    pass_fds=() if trace_fd is None else (trace_fd,), timeout=15)
            self.assertEqual(result.returncode, 0, result.stderr)
            # Each traced task has its own file. Inspect the task that claimed or published the message.
            owners = []
            for path in Path(logs).glob("syscall.*"):
                log = path.read_text()
                if f'"{self.box}/' in log and re.search(r"^\s*(?:\d+\.\d+\s+)?rename(?:at2?)?\(", log, re.M):
                    owners.append(log.splitlines())
            self.assertEqual(len(owners), 1)
            return owners[0]

    def receiver(self, *options, idle_timeout=1):
        driver = self.root / "driver"
        driver.write_text('#!/bin/sh\ncat >/dev/null\n' +
                          """printf '%s\\n' '{"type":"text_delta","text":"SYNC_OUTPUT_457"}' """ +
                          """'{"type":"done","finish_reason":"stop"}'\n""")
        driver.chmod(0o700)
        config = self.root / "config.toml"
        config.write_text(f'[defaults]\nmodel="offline"\nprovider="mock"\nshell="none"\n'
                          f'[providers.mock]\nbin="{driver}"\nmode="oneshot"\n')
        config.chmod(0o600)
        agent = self.root / "sync.agent"
        agent.write_text("prompt")
        return "-q", "--config", config, "--inbox", self.box, "--idle-timeout", str(idle_timeout), *options, agent

    def position(self, trace, syscalls, *needles, after=-1, positive=False):
        # -yy annotates descriptor arguments with their resolved file paths. Failed syscalls cannot be witnesses.
        for n in range(after + 1, len(trace)):
            line = trace[n]
            if line.partition("(")[0] not in syscalls or not all(part in line for part in needles):
                continue
            if re.search(r"\s=\s+([1-9]\d*|0)$" if not positive else r"\s=\s+[1-9]\d*$", line):
                return n
        self.fail(f"missing successful {sorted(syscalls)} with {needles} after trace line {after + 1}")

    # RFC §4.3-18 — 在 Linux 的真实 send 进程中观察同一 tmp 文件的有效写入、同步、关闭以及发布到 new 的改名。
    def test_send_syncs_and_closes_the_staged_file_before_publication(self):
        body = b"full payload in new\n"
        trace = self.trace("send", self.box, data=body)
        final, = (self.box / "new").iterdir()
        staged = self.box / "tmp" / final.name
        descriptor = f"<{staged}>"
        write = self.position(trace, WRITE, descriptor, positive=True)
        synced = self.position(trace, SYNC, descriptor, after=write)
        closed = self.position(trace, {"close"}, descriptor, after=synced)
        renamed = self.position(trace, RENAME, f'"{staged}"', f'"{final}"')
        # RFC-ASSERT §4.3-18
        self.assertEqual((closed < renamed, final.read_bytes().split(b"\n\n", 1)[1], staged.exists()),
                         (True, body, False))

    # RFC §4.3-61 — 向真实 Linux 发送进程的同步或原子改名注入 EIO。失败请求不会进入 new，同队列可重新发布完整正文。
    # RFC §5.4-11 — 两个实际 I/O 错误均使发送方退出 1，诊断只从 stderr 读取。
    def test_send_does_not_publish_a_message_when_sync_or_rename_fails(self):
        body = "未发布与重试\n第二行\n".encode()
        for stage, calls in (("sync", SYNC), ("rename", RENAME)):
            with self.subTest(stage=stage):
                self.box = self.root / stage
                log = self.root / f"{stage}.strace"
                fault = f"inject={','.join(sorted(calls))}:error=EIO"
                result = subprocess.run(["strace", "-qq", "-yy", "-s", "4096", "-o", log,
                                         "-e", "trace=%file,%desc", "-e", fault, os.environ["ANIX_RFC_BINARY"],
                                         "send", self.box], cwd=self.root, env=self.env, input=body,
                                        capture_output=True, timeout=12)
                trace = log.read_text().splitlines()
                staged_dir = str(self.box / "tmp")
                failed, = [index for index, row in enumerate(trace)
                           if row.partition("(")[0] in calls and staged_dir in row and "EIO" in row
                           and "INJECTED" in row]
                # RFC-ASSERT §5.4-11
                self.assertEqual((result.returncode, result.stdout, bool(result.stderr)), (1, b"", True), result.stderr)
                # RFC-ASSERT §4.3-61
                self.assertEqual(list((self.box / "new").iterdir()), [])
                if stage == "sync":
                    # RFC-ASSERT §4.3-61
                    self.assertFalse(any(row.partition("(")[0] in RENAME and staged_dir in row for row in trace))
                else:
                    synced = self.position(trace, SYNC, staged_dir)
                    # RFC-ASSERT §4.3-61
                    self.assertLess(synced, failed)

                self.trace("send", self.box, data=body)
                final, = (self.box / "new").iterdir()
                # RFC-ASSERT §4.3-61
                self.assertEqual(final.read_bytes().split(b"\n\n", 1)[1], body)

    # RFC §5.3-11 — 用真实 syscall 证明 SIGUSR2 写完同一个私有暂存文件后才发布完整路径，且随后才写入 fd 2。
    def test_usr2_publishes_the_complete_snapshot_before_reporting_its_path(self):
        event_file = self.root / "events.jsonl"
        diagnostics = self.root / "stderr"
        syscalls = self.root / "syscalls"
        with event_file.open("wb") as events, diagnostics.open("wb") as stderr:
            args = self.receiver(f"--trace-fd={events.fileno()}", idle_timeout=20)
            argv = ["strace", "-ff", "-qq", "-yy", "-s", "4096", "-o", syscalls, "-e", "trace=%file,%desc",
                    os.environ["ANIX_RFC_BINARY"], *args, "--", "snapshot input"]
            process = subprocess.Popen(argv, env=self.env, cwd=self.root, stdin=subprocess.DEVNULL,
                                       stdout=subprocess.DEVNULL, stderr=stderr, pass_fds=(events.fileno(),),
                                       start_new_session=True)

        def wait_for(description, observe):
            deadline = time.monotonic() + 8
            while time.monotonic() < deadline and process.poll() is None:
                if result := observe():
                    return result
                time.sleep(0.02)
            self.fail(f"waiting for {description}, rc={process.poll()}, stderr={diagnostics.read_bytes()!r}")

        def idle_pid():
            for line in event_file.read_bytes().split(b"\n")[:-1]:
                event = json.loads(line)
                if event["type"] == "idle":
                    return event["pid"]
            return None

        try:
            pid = wait_for("Core idle trace", idle_pid)
            os.kill(pid, signal.SIGUSR2)
            path_bytes = re.compile(rb"^(/tmp/anix_" + str(pid).encode() + rb"_[0-9]+\.ctx\.jsonl)\n", re.M)
            announced = wait_for("Core snapshot path on stderr", lambda: path_bytes.search(diagnostics.read_bytes()))
            final = Path(os.fsdecode(announced[1]))
            self.addCleanup(final.unlink, missing_ok=True)
            os.kill(pid, signal.SIGTERM)
            process.wait(timeout=5)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait(timeout=5)

        trace = syscalls.with_suffix(f".{pid}").read_text().splitlines()
        publish = self.position(trace, RENAME, f'"{final}"')
        staged, target = re.findall(r'"(/tmp/[^"]+)"', trace[publish])
        descriptor = f"<{staged}>"
        write = self.position(trace, WRITE, descriptor, positive=True)
        close = self.position(trace, {"close"}, descriptor, after=write)
        report = self.position(trace, WRITE, f"(2<{diagnostics}>", str(final), positive=True)
        content = final.read_bytes()
        frames = [json.loads(line) for line in content.splitlines()]
        # strace -yy identifies the staged file even if the runtime changes its name or reuses a descriptor.
        staged_writes = [int(match[1]) for line in trace[write:close] if descriptor in line
                         and line.partition("(")[0] in WRITE
                         and (match := re.search(r"\s=\s+(\d+)$", line))]
        # RFC-ASSERT §5.3-11
        self.assertEqual((target, close < publish < report, Path(staged).exists(), sum(staged_writes),
                          stat.S_IMODE(final.stat().st_mode), frames[0]["type"],
                          [(r["role"], r["text"]) for r in frames[1:] if r["role"] in ("user", "assistant")]),
                         (str(final), True, False, len(content), 0o600, "header",
                          [("user", "snapshot input"), ("assistant", "SYNC_OUTPUT_457")]))

    # RFC §5.2-14 — 对照两个唯一正文标记，从系统调用确认输入、输出各自写入后均有成功同步。
    # RFC §4.3-19 — 对同一封邮件同时观测 new→cur、输入同步、输出同步和 cur→done，验证严格提交顺序。
    # RFC §4.3-24 — 观察两份真实应答各自的写入、同步、关闭及原子投递；投递均在归档及输出同步之后。
    # RFC §8.4-09 — strace 观察 cycle_end 真正写入 FD 时所有回复已经投递，并核对事件与同批 WAL 节点。
    def test_inbox_orders_both_wal_syncs_before_archiving(self):
        for queue in ("tmp", "new", "cur", "done"):
            (self.box / queue).mkdir(mode=0o700, parents=True)
        messages = {"aa": ("SYNC_INPUT_783", self.root / "peer-a"), "zz": ("SYNC_INPUT_795", self.root / "peer-z")}
        # Publish in reverse of ASCII order so a coincidental directory iteration order is not required.
        for name in reversed(messages):
            message_id, peer = messages[name]
            # A live synchronous sender creates its private reply Maildir before publication.
            for queue in ("tmp", "new", "cur", "done"):
                (peer / queue).mkdir(mode=0o700, parents=True)
            (self.box / "new" / name).write_bytes(
                f"Anix-Message-Id: {message_id}\nAnix-Reply-To: {peer}\n\n{name}\n".encode())
        wal = self.root / "history.wal"
        event_file = self.root / "events.jsonl"
        with event_file.open("wb") as events:
            trace = self.trace(*self.receiver("-c", wal, "--inbox-debounce-ms", "0"), trace_fd=events.fileno())
        claims = [self.position(trace, RENAME, f'"{self.box / "new" / name}"', f'"{self.box / "cur" / name}"')
                  for name in messages]
        archives = [self.position(trace, RENAME, f'"{self.box / "cur" / name}"', f'"{self.box / "done" / name}"')
                    for name in messages]
        tag = f"<{wal}>"
        input_write = self.position(trace, WRITE, tag, *[message_id for message_id, _ in messages.values()],
                                    positive=True)
        input_sync = self.position(trace, SYNC, tag, after=input_write)
        output_write = self.position(trace, WRITE, tag, "SYNC_OUTPUT_457", positive=True)
        output_sync = self.position(trace, SYNC, tag, after=output_write)

        published = []
        replies = []
        for message_id, peer in messages.values():
            final, = (peer / "new").iterdir()
            staged = peer / "tmp" / final.name
            descriptor = f"<{staged}>"
            written = self.position(trace, WRITE, descriptor, message_id, positive=True)
            synced = self.position(trace, SYNC, descriptor, after=written)
            closed = self.position(trace, {"close"}, descriptor, after=synced)
            renamed = self.position(trace, RENAME, f'"{staged}"', f'"{final}"')
            published.append((written, closed, renamed))
            head, body = final.read_bytes().split(b"\n\n", 1)
            replies.append((f"Anix-In-Reply-To: {message_id}".encode() in head.splitlines(),
                            b"Anix-Exit-Code: 0" in head.splitlines(), body))

        cycle_end = self.position(trace, WRITE, f"<{event_file}>", "cycle_end", positive=True)
        rows = [json.loads(line) for line in wal.read_bytes().splitlines()]
        events = [json.loads(line) for line in event_file.read_bytes().splitlines()]
        start, = [event for event in events if event["type"] == "cycle_start"]
        end, = [event for event in events if event["type"] == "cycle_end"]
        ids = [message_id for message_id, _ in messages.values()]
        # RFC-ASSERT §5.2-14
        self.assertTrue(claims[0] < claims[1] < input_write < input_sync < output_write < output_sync)
        # RFC-ASSERT §4.3-24
        self.assertEqual((all(max([*archives, output_sync]) < write < close < rename
                              for write, close, rename in published), replies),
                         (True, [(True, True, b"SYNC_OUTPUT_457")] * len(messages)))
        # RFC-ASSERT §8.4-09
        self.assertEqual((all(rename < cycle_end for _, _, rename in published),
                          start.get("message_ids"), end.get("message_ids"), start.get("cycle_id") == end.get("cycle_id"),
                          end.get("leaf_id"), rows[-1].get("role")),
                         (True, ids, ids, True, rows[-1]["id"], "assistant"))
        # RFC-ASSERT §4.3-19
        self.assertGreater(min(archives), output_sync, {"claims": claims, "input_sync": input_sync,
                                                        "output_sync": output_sync, "archives": archives})

    # RFC §4.3-25 — 以 Linux 单进程系统调用的单调相对时间，测量发现 new/ 后到第一次认领的默认及覆盖下限。
    def test_default_and_explicit_debounce_delay_claim_after_discovery(self):
        for queue in ("tmp", "new", "cur", "done"):
            (self.box / queue).mkdir(mode=0o700, parents=True)
        for name, value, minimum in [("default-debounce", None, 0.098), ("overridden-debounce", "400", 0.398)]:
            with self.subTest(name=name):
                staged = self.box / "new" / name
                claimed = self.box / "cur" / name
                staged.write_text("timed message")
                options = [] if value is None else ["--inbox-debounce-ms", value]
                timed = self.trace(*self.receiver(*options), timestamps=True)
                syscalls = [line.strip().partition(" ") for line in timed]
                trace = [call.lstrip() for _, _, call in syscalls]
                first_scan = self.position(trace, {"getdents64"}, f'<{staged.parent}>', f'"{name}"', positive=True)
                claim = self.position(trace, RENAME, f'"{staged}"', f'"{claimed}"', after=first_scan)
                elapsed = sum(float(delta) for delta, _, _ in syscalls[first_scan + 1:claim + 1])
                # RFC-ASSERT §4.3-25
                self.assertGreaterEqual(elapsed, minimum)
