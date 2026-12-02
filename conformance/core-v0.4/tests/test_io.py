"""Real POSIX descriptors, pseudo-terminals and a replaceable shell, driven by an offline Provider."""
import hashlib
import itertools
import json
import os
from pathlib import Path
import pty
import re
import runpy
import select
import shlex
import signal
import socket
import subprocess
import sys
import time
import tty

from offline_app import OfflineApp
from test_history import text_frames, tool_frames


def pty_bytes(master):
    os.set_blocking(master, False)
    chunks = []
    while True:
        try:
            block = os.read(master, 4096)
        except BlockingIOError:
            break
        if not block:
            break
        chunks.append(block)
    return b"".join(chunks)


class PosixIO(OfflineApp):
    # RFC §1.2-02 — 原 shell 中直接运行发行示例，在 Provider 已关 stdout 后按一次 Ctrl+C，再运行管道读取退出状态。
    # RFC §5.3-02 — 收到 done 和 EOF 时 Provider 仍可存活；中断必须送达 TERM，两条终止 Trace 均报告 130。
    def test_ctrl_c_reaps_a_provider_after_stdout_eof_and_restores_the_pipeline(self):
        fixture = runpy.run_path(str(Path(__file__).resolve().parents[3] / "tests/terminal_fixture.py"))
        example = Path(os.environ["ANIX_RFC_APPLICATION"]) / "examples/bash.agent"
        output = fixture["interrupt_after_provider_stdout_eof"](self.root, Path(self.binary).parent, example)
        # RFC-ASSERT §1.2-02
        self.assertEqual((self.root / "result").read_bytes(), b"130", output)
        ends = [(row["type"], row["exit_code"]) for row in self.records(self.root / "trace")
                if row["type"] in ("cycle_end", "run_end")]
        # RFC-ASSERT §5.3-02
        self.assertEqual(((self.root / "stopped").exists(), (self.root / "natural-exit").exists(), ends),
                         (True, False, [("cycle_end", 130), ("run_end", 130)]), output)

    # RFC §4.2-06 — 同一轮使用外部 fd 4、9、Trace fd 与工具三个匿名通道，分别观察输入、Trace 和实际侧信道字节。
    # RFC §1.4-12 — 工具通过公布的环境变量访问通道，普通模式可另用数字 4 打开自己的文件。
    def test_core_input_trace_and_child_sidechannels_have_independent_descriptors(self):
        (self.root / "four").write_bytes(b"external four")
        (self.root / "nine").write_bytes("外部九".encode())
        probe = self.root / "descriptors.py"
        probe.write_text("""import json, os, stat
from pathlib import Path

def identity(metadata):
    return metadata.st_dev, metadata.st_ino

inputs = {identity(os.stat(name)) for name in ("four", "nine", "events")}
inherited = []
for fd in range(3, 10):
    try:
        inherited.append(identity(os.fstat(fd)) in inputs)
    except OSError:
        inherited.append(False)
channels = {key: stat.S_ISFIFO(os.stat(os.environ[key]).st_mode)
            for key in ("ANIX_OUT", "ANIX_ERR", "ANIX_CTL") if key in os.environ}
Path("descriptor-observation").write_text(json.dumps([any(inherited), channels]))
""")
        for mode in ("explicit", "reply"):
            with self.subTest(output=mode):
                self.calls.unlink(missing_ok=True)
                (self.root / "private-four").unlink(missing_ok=True)
                self.script({"shell": "/bin/sh", "output": mode})
                command = shlex.join([sys.executable, str(probe)]) + "; "
                if mode == "explicit":
                    command += """printf 'buffered tool bytes' > "$ANIX_OUT"; """
                else:
                    command += "exec 4>private-four; printf 'unrelated file' >&4; "
                command += """printf 'isolated diagnostic\n' > "$ANIX_ERR"; """
                command += """printf '%s\n' '{"op":"hold","id":"fd-separated","deadline_sec":30}' """
                command += """'{"op":"release","id":"fd-separated"}' > "$ANIX_CTL" """
                tool = {"type": "tool_call", "id": "descriptors", "name": "shell", "arguments": {"cmd": command}}
                (self.root / "responses.json").write_text(json.dumps([
                    [tool, {"type": "done", "finish_reason": "tool_calls"}],
                    [{"type": "text_delta", "text": "model bytes"}, {"type": "done", "finish_reason": "stop"}],
                ]))
                launch = 'exec "$@" 4<four 9<nine 6>events'
                args = ["/bin/sh", "-c", launch, "fixture", self.binary, "-q", "--trace-fd=6", self.agent, "--", "args"]
                result = subprocess.run(args, cwd=self.root, env=self.env, input=b"stdin", capture_output=True, timeout=8)
                self.assertEqual(result.returncode, 0, result.stderr)
                first, _ = self.records(self.calls)
                user, = [row["text"] for row in first["ir"] if row.get("role") == "user"]
                seen = json.loads((self.root / "descriptor-observation").read_bytes())
                trace = self.records(self.root / "events")
                lease = [(e["type"], e["id"]) for e in trace if e["type"] in ("hold_started", "hold_released")]
                channels = {"ANIX_ERR": True, "ANIX_CTL": True}
                if mode == "explicit":
                    channels["ANIX_OUT"] = True
                private = self.root / "private-four"
                # RFC-ASSERT §4.2-06, §1.4-12
                self.assertEqual((user, seen, lease, trace[-1]["type"], result.stdout, result.stderr,
                                  private.read_bytes() if private.exists() else None),
                                 ('args\n\nstdin\n\n<input fd="4">\nexternal four\n</input>'
                                  '\n\n<input fd="9">\n外部九\n</input>',
                                  [False, channels], [("hold_started", "fd-separated"), ("hold_released", "fd-separated")],
                                  "run_end", b"buffered tool bytes" if mode == "explicit" else b"model bytes",
                                  b"isolated diagnostic\n", b"unrelated file" if mode == "reply" else None))

    # RFC §4.1-01 — CLI 与 stdin 正文不加标签；额外 fd 以空行分段，保留各段内部换行。
    # RFC §4.1-02 — 倒序打开 fd 9、6、4；fd 7 已关闭、6 专供 Trace，只有 fd 4 和 9 按编号进入 IR。
    # RFC §4.1-03 — 已打开的 fd 3 默认保持空；显式复用 fd 6 时 Trace 可解码且未混入初始输入。
    def test_multiplexed_input_skips_closed_and_trace_descriptors(self):
        (self.root / "four").write_bytes(b"four\n")
        (self.root / "nine").write_bytes("九".encode())
        # Use shell redirections to assign exact descriptor numbers, independent of the test runner's open fds.
        launch = 'exec "$@" 9<nine 7<&- 6<>wire 4<four 3>unused'
        result = subprocess.run(["/bin/sh", "-c", launch, "fixture", self.binary, "-q", "--trace-fd=6",
                                 self.agent, "--", "-dash", "next"], cwd=self.root, env=self.env,
                                input=b"stdin\nsecond", capture_output=True, timeout=6)
        self.assertEqual(result.returncode, 0, result.stderr)
        ir = self.records(self.calls)[0]["ir"]
        text, = [r["text"] for r in ir if r.get("role") == "user"]
        # RFC-ASSERT §4.1-01, §4.1-02
        self.assertEqual(text, '-dash next\n\nstdin\nsecond\n\n<input fd="4">\nfour\n\n</input>'
                               '\n\n<input fd="9">\n九\n</input>')
        # RFC-ASSERT §4.1-03
        self.assertEqual(((self.root / "unused").read_bytes(), self.records(self.root / "wire")[-1]["type"]),
                         (b"", "run_end"))

    # RFC §4.1-06 — 非 TTY stdin 的部分内容已被 Core 读取但写端仍在线，推理必须等 EOF 并保留后来字节。
    # RFC §4.1-07 — fd 4 自己的写端同样决定何时输入完整，包括跨两次写入的 UTF-8。
    def test_main_and_static_input_wait_for_both_live_writers_to_close(self):
        extra = self.root / "extra"
        os.mkfifo(extra, 0o600)
        stdin_read, stdin_write = os.pipe()
        with (os.fdopen(stdin_read, "rb", buffering=0) as stdin_source,
              os.fdopen(stdin_write, "wb", buffering=0) as stdin_sink,
              os.fdopen(os.open(extra, os.O_RDONLY | os.O_NONBLOCK), "rb", buffering=0) as extra_source,
              os.fdopen(os.open(extra, os.O_WRONLY | os.O_NONBLOCK), "wb", buffering=0) as extra_sink):
            argv = ["/bin/sh", "-c", 'exec "$@" 4<extra', "fixture", self.binary, "-q",
                    self.agent, "--", "positional"]
            with subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=stdin_source,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
                try:
                    primary = "主输入和后半段".encode()
                    secondary = "第四号和后半段".encode()
                    pipes = {stdin_source: (stdin_sink, primary), extra_source: (extra_sink, secondary)}
                    for sink, payload in pipes.values():
                        sink.write(payload[:2])
                    before_eof = []
                    deadline = time.monotonic() + 6
                    while pipes:
                        readable, _, _ = select.select(list(pipes), [], [], 0)
                        # Neither observer consumes bytes. A prefix vanishes only after Anix reads it.
                        drained = list(pipes.keys() - set(readable))
                        if not drained:
                            self.assertIsNone(child.poll(), "Core exited while input writers were open")
                            self.assertLess(time.monotonic(), deadline, "waiting for a consumed prefix")
                            time.sleep(0.01)
                        for source in drained:
                            before_eof.append((child.poll(), self.calls.exists()))
                            sink, payload = pipes.pop(source)
                            sink.write(payload[2:])
                            sink.close()
                    out, err = child.communicate(timeout=6)
                finally:
                    if child.poll() is None:
                        child.kill()
                        child.communicate()
        call, = self.records(self.calls)
        users = [row["text"] for row in call["ir"] if row.get("role") == "user"]
        # RFC-ASSERT §4.1-06, §4.1-07
        self.assertEqual((before_eof, child.returncode, out, users),
                         ([(None, False), (None, False)], 0, b"answer",
                          ['positional\n\n主输入和后半段\n\n<input fd="4">\n第四号和后半段\n</input>']), err)

    # RFC §5.3-09 — fd 4 已被实际读取并等待 EOF 时，SIGINT 仍应经 Core 返回 130。
    # RFC §5.3-10 — 在同一输入阶段发送 SIGTERM，应经 Core 返回 143。
    # RFC §4.3-48 — 两种信号退出都必须发送一次已配置的退出通知，同时不提前开始推理。
    def test_interrupt_while_draining_static_input_still_sends_notification(self):
        fifo = self.root / "unclosed-input"
        os.mkfifo(fifo, 0o600)
        for sig in (signal.SIGINT, signal.SIGTERM):
            with self.subTest(signal=sig.name):
                notify = self.root / f"notice-{sig.name}"
                with (os.fdopen(os.open(fifo, os.O_RDONLY | os.O_NONBLOCK), "rb") as observer,
                      os.fdopen(os.open(fifo, os.O_WRONLY | os.O_NONBLOCK), "wb", buffering=0) as writer):
                    launcher = 'exec "$@" 4<unclosed-input'
                    argv = ["/bin/sh", "-c", launcher, "fixture", self.binary, "-q", "--notify", notify,
                            self.agent, "--", "blocked input"]
                    with subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as process:
                        try:
                            writer.write(b"fixture prefix before EOF")
                            deadline = time.monotonic() + 5
                            while select.select([observer], [], [], 0)[0]:
                                self.assertIsNone(process.poll(), "Core exited before reading fd 4")
                                self.assertLess(time.monotonic(), deadline, "waiting for Core to consume the prefix")
                                time.sleep(0.01)
                            self.assertIsNone(process.poll())
                            process.send_signal(sig)
                            out, err = process.communicate(timeout=5)
                        finally:
                            if process.poll() is None:
                                process.kill()
                                process.communicate()
                notices = [path.read_bytes().partition(b"\n\n")[0] for path in (notify / "new").glob("*")]
                status = 128 + sig.value
                # RFC-ASSERT §4.3-48, §5.3-09, §5.3-10
                self.assertEqual((process.returncode, out, self.calls.exists(),
                                  [[line for line in head.splitlines() if line.startswith(b"Anix-Exit-Code: ")]
                                   for head in notices]),
                                 (status, b"", False, [[f"Anix-Exit-Code: {status}".encode()]]), err)

    # RFC §4.1-03 — 已打开 fd 3 而未声明 Trace 时不写；读端、关闭描述符和低于 3 的编号均拒绝。
    def test_trace_is_opt_in_and_rejects_nonwriteable_descriptors(self):
        for redirect, options, code in [('3>three', [], 0), ('3>three', ['--trace-fd=3'], 0),
                                        ('3</dev/null', ['--trace-fd=3'], 2),
                                        ('9>&-', ['--trace-fd=9'], 2), ('3>three', ['--trace-fd=2'], 2)]:
            with self.subTest(redirect=redirect, options=options):
                argv = ["/bin/sh", "-c", 'exec "$@" ' + redirect, "fixture", self.binary, "-q",
                        *options, self.agent, "--", "input"]
                r = subprocess.run(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                   capture_output=True, timeout=6)
                # RFC-ASSERT §4.1-03
                self.assertEqual(r.returncode, code, r.stderr)
                if code == 0:
                    # RFC-ASSERT §4.1-03
                    self.assertEqual(bool((self.root / "three").stat().st_size), bool(options))

    # RFC §4.1-01 — 保持 PTY 主端打开，不写字节也不发送 EOF；有位置参数的单次调用和无参数 inbox 均应退出。
    def test_tty_stdin_never_requires_eof_for_arguments_or_idle_inbox(self):
        master, slave = pty.openpty()
        try:
            for options, args, expected in [([], ["tty-input"], b"answer"),
                                            (["--inbox", self.root / "queue", "--idle-timeout", "1"], [], b"")]:
                with self.subTest(options=options):
                    r = subprocess.run([self.binary, "-q", *options, self.agent, "--", *args], cwd=self.root,
                                       env=self.env, stdin=slave, capture_output=True, timeout=7)
                    # RFC-ASSERT §4.1-01
                    self.assertEqual((r.returncode, r.stdout), (0, expected), r.stderr)
        finally:
            os.close(slave)
            os.close(master)

    # RFC §4.1-04 — 原始 PTY 禁用终端自己的换行转换；pipe 与 TTY 分别接收原文及恰好一个结尾换行。
    def test_reply_newline_depends_on_output_tty_and_last_byte(self):
        for tail in ("非空", "非空\n"):
            for shell in ("none", "/bin/sh"):
                with self.subTest(tail=tail, shell=shell):
                    self.script({"shell": shell})
                    frames = [{"type": "text_delta", "text": tail}, {"type": "done", "finish_reason": "stop"}]
                    (self.root / "responses.json").write_text(json.dumps([frames]))
                    pipe = self.success()
                    self.calls.unlink()
                    master, slave = pty.openpty()
                    try:
                        tty.setraw(slave)
                        r = subprocess.run([self.binary, "-q", self.agent, "--", "input"], cwd=self.root,
                                           env=self.env, stdin=subprocess.DEVNULL, stdout=slave,
                                           stderr=subprocess.PIPE, timeout=6)
                        self.assertEqual(r.returncode, 0, r.stderr)
                        # Output is short and the process has already exited.
                        terminal = pty_bytes(master)
                    finally:
                        os.close(slave)
                        os.close(master)
                    # RFC-ASSERT §4.1-04
                    self.assertEqual((pipe.stdout, terminal), (tail.encode(), "非空\n".encode()))

    # RFC §4.1-09 — 原始 PTY 观察 auto 的推理摘要、中间文本、工具诊断和 usage，核对 ANSI 重置在换行前。
    def test_auto_stderr_finishes_terminal_phases_without_repeating_the_reply(self):
        self.script({"shell": "/bin/sh"})
        tool = {"type": "tool_call", "name": "shell", "id": "diagnostic",
                "arguments": {"cmd": 'printf "tool diagnostic\\n" > "$ANIX_ERR"'}}
        frames = [[{"type": "reasoning_delta", "text": "fixture reasoning"},
                   {"type": "text_delta", "text": "buffered intermediate"}, tool,
                   {"type": "usage", "input_tokens": 20, "output_tokens": 4},
                   {"type": "done", "finish_reason": "tool_calls"}],
                  [{"type": "text_delta", "text": "final response"},
                   {"type": "usage", "input_tokens": 30, "output_tokens": 6},
                   {"type": "done", "finish_reason": "stop"}]]
        (self.root / "responses.json").write_text(json.dumps(frames))
        master, slave = pty.openpty()
        try:
            tty.setraw(slave)
            auto = subprocess.run([self.binary, self.agent, "--", "input"], cwd=self.root, env=self.env,
                                  stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=slave, timeout=6)
            raw = pty_bytes(master)
        finally:
            os.close(slave)
            os.close(master)
        quiet = self.success("-q")
        usage, = [line for line in raw.splitlines(keepends=True) if b"[usage]" in line]
        plain = re.sub(rb"\x1b\[[0-9;]*m", b"", raw)
        # RFC-ASSERT §4.1-09
        self.assertEqual((auto.returncode, auto.stdout, quiet.stdout, quiet.stderr,
                          b"fixture reasoning\n" in plain, b"buffered intermediate\n" in plain,
                          b"[shell] $ " in plain, b"tool diagnostic\n" in plain, b"final response" in plain,
                          usage.startswith(b"\x1b[2m[usage]"), usage.endswith(b"\x1b[0m\n")),
                         (0, b"final response", b"final response", b"tool diagnostic\n",
                          True, True, True, True, False, True, True), raw)

    # RFC §4.1-08 — 同一 Provider 已发送第一段且还不能发送 done；纯文本模式可先读到字节，工具模式必须缓冲。
    def test_reply_commits_before_done_only_in_pure_text_mode(self):
        first = "先到".encode()
        final = "再到".encode()
        gate = self.root / "release-provider"
        program = self.root / "first"
        program.write_text(f"#!{sys.executable}\n" + """import json, sys, time
from pathlib import Path
sys.stdin.buffer.read()
print(json.dumps({"type":"text_delta","text":"先到"}), flush=True)
deadline = time.monotonic() + 9
while not Path("release-provider").exists():
    if time.monotonic() >= deadline:
        raise SystemExit(90)
    time.sleep(0.01)
print(json.dumps({"type":"text_delta","text":"再到"}), flush=True)
print(json.dumps({"type":"done","finish_reason":"stop"}), flush=True)
""")
        self.env["ANIX_TRACE_LEVEL"] = "deltas"
        for shell in ("none", "/bin/sh"):
            with self.subTest(shell=shell):
                self.script({"shell": shell})
                gate.unlink(missing_ok=True)
                with self.trace.open("wb") as trace:
                    argv = [self.binary, "-q", f"--trace-fd={trace.fileno()}", self.agent, "--", "input"]
                    with subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                          stdout=subprocess.PIPE, stderr=subprocess.PIPE, pass_fds=(trace.fileno(),)) as child:
                        try:
                            deadline = time.monotonic() + 6
                            while b'"type":"text_delta"' not in self.trace.read_bytes():
                                self.assertIsNone(child.poll(), "Core exited before recording the first Provider delta")
                                self.assertLess(time.monotonic(), deadline, "waiting for Core to receive the first delta")
                                time.sleep(0.01)
                            available, _, _ = select.select([child.stdout], [], [], 3 if shell == "none" else 0.4)
                            early = os.read(child.stdout.fileno(), 4096) if available else b""
                            gate.touch()
                            rest, err = child.communicate(timeout=6)
                        finally:
                            gate.touch()
                            if child.poll() is None:
                                child.kill()
                                child.communicate()
                # RFC-ASSERT §4.1-08
                self.assertEqual((child.returncode, early, rest, err),
                                 (0, first, final, b"") if shell == "none" else (0, b"", first + final, b""))

    def configure_shell_rounds(self, *commands, output="explicit"):
        self.script({"shell": "/bin/sh", "output": output})
        rounds = [tool_frames(command, f"call-{i}") for i, command in enumerate(commands, 1)]
        rounds.append(text_frames("final reply"))
        (self.root / "responses.json").write_text(json.dumps(rounds))

    # RFC §4.1-15 — 两路二进制都超过 1 MiB；含 NUL 和非法 UTF-8 的原始 stdout 无尾 LF，-q 下诊断只到 stderr。
    # RFC §4.2-07 — 真实 Shell 同时启动两个管道写者；单独捕获的工具 stdout/stderr 仍只在下一轮模型请求中出现。
    def test_parallel_binary_sidechannels_arrive_in_full_without_entering_the_tool_result(self):
        stdout_bytes = bytes(range(256)) * 4608 + b"out-tail"
        stderr_bytes = bytes(reversed(range(256))) * 5120 + b"err-tail\n"
        (self.root / "out-payload").write_bytes(stdout_bytes)
        (self.root / "err-payload").write_bytes(stderr_bytes)
        self.configure_shell_rounds("""
cat out-payload > "$ANIX_OUT" & out_writer=$!
cat err-payload > "$ANIX_ERR" & err_writer=$!
printf 'captured-out\n'
printf 'captured-err\n' >&2
wait "$out_writer" && wait "$err_writer"
""")
        result = self.invoke("-q", timeout=15)
        self.assertEqual(result.returncode, 0, result.stderr[-512:])
        for channel, actual, expected in (("stdout", result.stdout, stdout_bytes), ("stderr", result.stderr, stderr_bytes)):
            with self.subTest(channel=channel):
                # Keep binary failure output bounded and distinguish truncation from corruption.
                # RFC-ASSERT §4.1-15
                self.assertEqual((len(actual), hashlib.sha256(actual).hexdigest()),
                                 (len(expected), hashlib.sha256(expected).hexdigest()))
        requests = self.records(self.calls)
        tool, = [row for row in requests[-1]["ir"] if row.get("role") == "tool"]
        anchor, *lines = tool["text"].splitlines()
        # RFC-ASSERT §4.2-07
        self.assertEqual((len(requests), tool["tool_call_id"], anchor, sorted(lines)),
                         (2, "call-1", f'[t{tool["turn_id"]}] exit=0', ["captured-err", "captured-out"]))

    # RFC §4.1-18 — 外部 fd 1 已有排队数据；立即读取或稍后读取，都必须按序拿回已交付的全部工具字节。
    # RFC §4.2-09 — 对相同负载单独堵住 fd 2，读取恢复后仍须完整收到 ANIX_ERR 的原始内容。
    def test_explicit_output_survives_a_temporarily_full_downstream(self):
        payload = bytes(range(256)) * 64 + b"EOF"
        (self.root / "payload").write_bytes(payload)
        started = self.root / "writer-started"
        other_stream = self.root / "other-stream"
        for channel, delayed in itertools.product(("ANIX_OUT", "ANIX_ERR"), (False, True)):
            with self.subTest(channel=channel, delayed_reader=delayed):
                self.configure_shell_rounds(f'touch writer-started && cat payload > "${channel}"')
                self.calls.unlink(missing_ok=True)
                started.unlink(missing_ok=True)
                reader, writer = socket.socketpair()
                with reader, writer, other_stream.open("wb") as other:
                    # Fill the caller's socket before handing fd 1 to Core. Count short sends too.
                    writer.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4096)
                    writer.setblocking(False)
                    queued = 0
                    try:
                        while True:
                            queued += writer.send(b"p" * 4096)
                    except BlockingIOError:
                        pass
                    writer.setblocking(True)
                    argv = [self.binary, "-q", self.agent, "--", "relay"]
                    stdout, stderr = (writer, other) if channel == "ANIX_OUT" else (other, writer)
                    with subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                          stdout=stdout, stderr=stderr) as child:
                        writer.close()
                        try:
                            if delayed:
                                deadline = time.monotonic() + 6
                                while not started.exists():
                                    self.assertIsNone(child.poll(), "tool never started")
                                    self.assertLess(time.monotonic(), deadline, "tool did not reach its write")
                                    time.sleep(0.01)
                                # Implementations may wait for the caller or advance to the next request.
                                # Both schedules are valid. Always resume reading within this bound.
                                deadline = time.monotonic() + 1.5
                                while self.calls.read_bytes().count(b"\n") < 2 and time.monotonic() < deadline:
                                    time.sleep(0.01)
                            reader.settimeout(6)
                            output = bytearray()
                            while chunk := reader.recv(65536):
                                output.extend(chunk)
                            status = child.wait(timeout=6)
                        finally:
                            if child.poll() is None:
                                child.kill()
                                child.wait(timeout=6)
                self.assertEqual(output[:queued], b"p" * queued, "caller data changed before the tool payload")
                delivered = output[queued:]
                calls = self.records(self.calls)
                tool, = [row for row in calls[-1]["ir"] if row.get("role") == "tool"]
                self.assertEqual((len(calls), status, tool["text"].splitlines()[0], other_stream.read_bytes()),
                                 (2, 0, f'[t{tool["turn_id"]}] exit=0', b""))
                # RFC-ASSERT §4.1-18, §4.2-09
                self.assertEqual((len(delivered), hashlib.sha256(delivered).hexdigest()),
                                 (len(payload), hashlib.sha256(payload).hexdigest()))

    # RFC §4.2-08 — 外部 fd 1/2 指向已有文件；两轮 Shell 每次重新用 > 打开侧信道，文件前缀和未写尾部必须保留。
    # RFC §4.1-16 — 分别给父进程带偏移的普通文件和 O_APPEND 文件，逐字核对两个目的地与最终共享文件偏移。
    def test_reopening_shell_channels_preserves_redirected_files_and_offsets(self):
        out = self.root / "delivered"
        err = self.root / "diagnostic"
        self.configure_shell_rounds(
            """printf first > "$ANIX_OUT"; printf 'one\\n' > "$ANIX_ERR"; printf second > "$ANIX_OUT";""",
            """printf third > "$ANIX_OUT"; printf 'two\\n' > "$ANIX_ERR"; printf 'three\\n' > "$ANIX_ERR";""")
        out_data, err_data = b"firstsecondthird", b"one\ntwo\nthree\n"
        for mode in ("r+b", "ab"):
            with self.subTest(mode=mode):
                self.calls.unlink(missing_ok=True)
                prefix, suffix = b"prefix\x00", b"\xffuntouched-tail"
                out.write_bytes(prefix + b"." * len(out_data) + suffix)
                err.write_bytes(prefix + b"?" * len(err_data) + suffix)
                originals = (out.read_bytes(), err.read_bytes())
                with out.open(mode, buffering=0) as out_fd, err.open(mode, buffering=0) as err_fd:
                    for stream in (out_fd, err_fd):
                        stream.seek(len(prefix))
                    proc = subprocess.run([self.binary, "-q", self.agent, "--", "redirect"], cwd=self.root, env=self.env,
                                          stdin=subprocess.DEVNULL, stdout=out_fd, stderr=err_fd, timeout=10)
                    positions = (out_fd.tell(), err_fd.tell())
                requests = self.records(self.calls)
                replies = [row for row in requests[-1]["ir"] if row.get("role") == "tool"]
                self.assertEqual((proc.returncode, len(requests), [row["tool_call_id"] for row in replies]),
                                 (0, 3, ["call-1", "call-2"]))
                expected = tuple(original + data if mode == "ab" else prefix + data + suffix
                                 for original, data in zip(originals, (out_data, err_data)))
                # RFC-ASSERT §4.2-08
                self.assertEqual((out.read_bytes(), err.read_bytes()), expected)
                # RFC-ASSERT §4.1-16
                self.assertEqual(positions, tuple(len(value) - (len(suffix) if mode == "r+b" else 0)
                                                  for value in expected))

    # RFC §4.1-17 — -q 提交成功时 stderr 只含显式诊断；对比一轮与两轮写入、首段有无 LF，最后一段以非文本字节结束。
    def test_quiet_diagnostics_keep_byte_boundaries_between_tool_rounds(self):
        last = b"last\xff"
        (self.root / "diag-last").write_bytes(last)
        for first, same_tool in ((b"first", True), (b"first\n", False), (b"first", False)):
            with self.subTest(first=first, same_tool=same_tool):
                (self.root / "diag-first").write_bytes(first)
                commands = ['cat diag-first > "$ANIX_ERR"', 'cat diag-last > "$ANIX_ERR"']
                if same_tool:
                    commands = [" && ".join(commands)]
                self.configure_shell_rounds(*commands, output="reply")
                proc = self.invoke("-q")
                self.assertEqual((proc.returncode, proc.stdout, len(self.records(self.calls))),
                                 (0, b"final reply", len(commands) + 1))
                # RFC-ASSERT §4.1-17
                self.assertEqual(proc.stderr, first + last)

    def run_shell_peer(self, mode, args=None):
        fixture = Path(__file__).resolve().parents[1] / "fixtures/shell_peer.py"
        peer = self.root / "peer"
        peer.write_text(f"#!{sys.executable}\n" + fixture.read_text())
        peer.chmod(0o700)
        self.script({"shell": f"{peer} prefix-one prefix-two", "output": mode})
        if args is None:
            args = {"cmd": "body with spaces", "timeout_sec": 4, "kill_on_timeout": True}
        frames = [[{"type": "text_delta", "text": "INTERMEDIATE"},
                   {"type": "tool_call", "id": "round-1", "name": "shell", "arguments": args},
                   {"type": "done", "finish_reason": "tool_calls"}],
                  [{"type": "text_delta", "text": "FINAL"}, {"type": "done", "finish_reason": "stop"}]]
        (self.root / "responses.json").write_text(json.dumps(frames))
        result = self.success("-q", stdin=b"external stdin")
        return result, json.loads((self.root / "shell-observation").read_bytes()), args

    # RFC §4.1-04 — 回复模式只写最终轮，explicit 仅写工具原始字节，none 完全静默。
    # RFC §4.1-05 — 在 -q 下 stderr 逐字等于 ANIX_ERR，模型中间文本、usage 和工具捕获流均被隔离。
    # RFC §4.2-01 — 工具实际 fstat(0) 为 /dev/null 的同一字符设备。
    # RFC §4.2-02 — 工具的 stdout 和 stderr 都进入下一轮 tool 消息，保持 tool_call_id。
    # RFC §4.2-03 — 只有 explicit 公布 ANIX_OUT，重复打开匿名管道仍顺序交付两个含非文本字节的片段。
    # RFC §4.2-04 — ANIX_ERR 在三种模式下都是可写管道，其数据出现在父进程 fd 2。
    # RFC §4.2-05 — ANIX_CTL 在三种模式下都指向管道。
    # RFC §3.4-26 — 父进程给出伪造侧信道后，工具仍只看到当前模式分配的真实匿名管道。
    # RFC §6.1-01 — 核实外部 shell 收到的完整前置参数、-c、原 cmd、工作目录及独立进程组。
    # RFC §6.1-02 — 退出 124 的工具输出带对应 turn_id 锚点和 is_error，再进入 Provider。
    def test_shell_channels_and_turn_result_for_all_output_modes(self):
        for key in ("ANIX_OUT", "ANIX_ERR", "ANIX_CTL"):
            self.env[key] = str(self.root / ("stale-" + key))
        for mode, expected in (("reply", b"FINAL"), ("explicit", b"one\x00two\xff"), ("none", b"")):
            with self.subTest(mode=mode):
                result, peer, args = self.run_shell_peer(mode)
                # RFC-ASSERT §4.1-04, §4.2-03, §3.4-26
                self.assertEqual((result.stdout, peer["channels"].get("ANIX_OUT")),
                                 (expected, True if mode == "explicit" else None))
                # RFC-ASSERT §4.1-05, §4.2-04, §3.4-26
                self.assertEqual((result.stderr, peer["channels"]["ANIX_ERR"]), (b"PEER-DIAGNOSTIC\n", True))
                # RFC-ASSERT §4.2-01, §4.2-05, §3.4-26
                self.assertEqual((peer["stdin_devnull"], peer["channels"]["ANIX_CTL"]), (True, True))
                # RFC-ASSERT §6.1-01
                self.assertEqual((peer["args"], peer["cwd"], peer["pid"] == peer["pgrp"]),
                                 (["prefix-one", "prefix-two", "-c", args["cmd"]], str(self.root), True))
                tool, = [r for r in self.records(self.calls)[-1]["ir"] if r.get("role") == "tool"]
                # RFC-ASSERT §4.2-02
                self.assertEqual((tool["tool_call_id"], "TOOL-STDOUT" in tool["text"], "TOOL-STDERR" in tool["text"]),
                                 ("round-1", True, True))
                # RFC-ASSERT §6.1-02
                self.assertEqual((tool["text"].splitlines()[0], tool["is_error"]),
                                 (f'[t{tool["turn_id"]}] exit=124', True))

    # RFC §2-01 — 工具实际收到的 PATH 首项是私有工具目录，并保留其余继承目录的顺序。
    # RFC §3.4-05 — 父环境传入的普通标识和两个观测变量继承，其他测试用 ANIX_* 与父配置被清理。
    # RFC §3.4-25 — 父进程提供 Trace FD 时，工具仍不会收到 ANIX_TRACE_FD、配置或自定义 ANIX 变量。
    # RFC §3.4-28 — 普通标识与合成 OPENAI_API_KEY 均按非 ANIX 命名空间规则保留。
    # RFC §3.4-06 — 父 ANIX_INBOX 不启用消费模式，也不传给单次调用的工具。
    # RFC §6.1-03 — 调用中的参数经 ANIX_TOOL_ARGS 完整回读，同时单独提供有效超时与 kill 标记。
    # RFC §3.1-19 — 启动时提供的 ANIX_INBOX 不会启用收件或进入工具的环境。
    def test_shell_environment_and_generic_tool_args(self):
        # Install one helper to exercise the FHS tool directory in the temporary home.
        tools = self.root / ".local/libexec/anix/tools"
        tools.mkdir(parents=True)
        helper = tools / "sample-helper"
        helper.write_text("#!/bin/sh\nexit 0\n")
        helper.chmod(0o700)
        bogus = self.root / "inherited-inbox"
        self.env.update(ANIX_INBOX=str(bogus), ANIX_TEST_PARENT_ONLY="parent", ANIX_LOG="info",
                        ANIX_TRACE_LEVEL="events", ANIX_TRACE_FD="2", PEER_MARKER="inherited",
                        OPENAI_API_KEY="fixture-only-key")
        _, peer, args = self.run_shell_peer("reply")
        env = peer["env"]
        # RFC-ASSERT §2-01
        self.assertEqual(peer["path"], [str(self.root / ".local/libexec/anix/tools"), "/usr/bin", "/bin"])
        # RFC-ASSERT §3.4-05, §3.4-25
        self.assertEqual(([env[k] for k in ("ANIX_LOG", "ANIX_TRACE_LEVEL", "PEER_MARKER")],
                          {"ANIX_MODEL", "ANIX_TEST_PARENT_ONLY", "ANIX_TRACE_FD", "ANIX_CONFIG"} & env.keys()),
                         (["info", "events", "inherited"], set()))
        # RFC-ASSERT §3.4-28
        self.assertEqual((env.get("PEER_MARKER"), env.get("OPENAI_API_KEY")), ("inherited", "fixture-only-key"))
        # RFC-ASSERT §3.4-06, §3.1-19
        self.assertEqual(("ANIX_INBOX" in env, bogus.exists()), (False, False))
        # RFC-ASSERT §6.1-03
        self.assertEqual((json.loads(env["ANIX_TOOL_ARGS"]), int(env["ANIX_EXEC_TIMEOUT_SEC"]),
                          env["ANIX_EXEC_KILL_ON_TIMEOUT"] in ("1", "true")), (args, 4, True))

    # RFC §3.4-27 — 可选参数按帧独立注入。省略值不会使用父环境旧值，显式 false 保持 false，完整 JSON 不变。
    def test_tool_execution_options_preserve_false_absence_and_complete_arguments(self):
        self.env.update(ANIX_EXEC_TIMEOUT_SEC="123", ANIX_EXEC_KILL_ON_TIMEOUT="1", ANIX_TOOL_ARGS='{"old":true}')
        base = {"cmd": "保持参数", "extension": {"sequence": [0, None, "日本語"]}}
        flags = {None: None, "0": False, "false": False, "1": True, "true": True}
        for inputs, timeout, kill in (({}, None, None), ({"timeout_sec": 7}, 7, None),
                                      ({"kill_on_timeout": False}, None, False),
                                      ({"timeout_sec": 7, "kill_on_timeout": True}, 7, True)):
            with self.subTest(inputs=inputs):
                arguments = base | inputs
                _, peer, _ = self.run_shell_peer("reply", arguments)
                env = peer["env"]
                raw_timeout = env.get("ANIX_EXEC_TIMEOUT_SEC")
                raw_kill = env.get("ANIX_EXEC_KILL_ON_TIMEOUT")
                # RFC-ASSERT §3.4-27
                self.assertEqual((json.loads(env["ANIX_TOOL_ARGS"]), None if raw_timeout is None else int(raw_timeout),
                                  flags.get(raw_kill, raw_kill)), (arguments, timeout, kill))

    # RFC §1.2-02 — 在有作业控制的 Bash 前台管道中按一次 Ctrl+C，原 shell 应恢复并可再次执行管道。
    # RFC §5.3-02 — Provider 已读完整输入时发送终端 VINTR；退出 130、丢弃未完成回答并发出通知。
    def test_terminal_ctrl_c_interrupts_active_provider_and_restores_pipeline_prompt(self):
        fixture = runpy.run_path(str(Path(__file__).resolve().parents[3] / "tests/terminal_fixture.py"))
        controlling_terminal = fixture["controlling_terminal"]
        read_until = fixture["read_until"]
        provider = self.root / "first"
        provider.write_text(f"""#!{sys.executable}
from pathlib import Path
import sys
import time
sys.stdin.buffer.read()
Path("provider-ready").touch()
time.sleep(15)
""")
        prompt = b"rfc-prompt$ "
        self.env.update(TERM="dumb", PS1=prompt.decode())
        notify = self.root / "interrupt-notify"
        shell = ["/bin/bash", "--noprofile", "--norc", "-i"]
        with controlling_terminal(shell, self.root, self.env) as (terminal, _):
            read_until(terminal, prompt)
            os.write(terminal, b"stty -g > tty-before\n")
            read_until(terminal, prompt)
            args = [self.binary, "-q", "-c", self.wal.name, "--notify", notify.name,
                    self.agent.relative_to(self.root)]
            command = "printf 'piped question' | " + shlex.join(map(str, args)) + " > interrupted-output\n"
            # A short terminal command avoids readline redisplay exhausting
            # the PTY's output buffer while we wait on the Provider marker.
            (self.root / "start-pipeline").write_text(command)
            os.write(terminal, b". ./start-pipeline\n")
            deadline = time.monotonic() + 6
            while not (self.root / "provider-ready").exists():
                if time.monotonic() >= deadline:
                    self.fail("the offline Provider did not receive the foreground pipeline input")
                time.sleep(0.02)
            # Exercise the terminal driver's foreground-group signal, rather
            # than delivering SIGINT directly to an individual process.
            os.write(terminal, b"\x03")
            read_until(terminal, prompt)
            os.write(terminal, b'printf "%s" "$?" > interrupt-status; stty -g > tty-after; '
                              b'printf recovered | cat > recovered\n')
            read_until(terminal, prompt)
            os.write(terminal, b"exit\n")
        def read(name):
            return (self.root / name).read_bytes()

        # RFC-ASSERT §1.2-02
        self.assertEqual((read("tty-after"), read("recovered")), (read("tty-before"), b"recovered"))
        reply, = (notify / "new").iterdir()
        persisted = [row["role"] for row in self.records(self.wal) if row.get("role") == "assistant"]
        # RFC-ASSERT §5.3-02
        self.assertEqual((read("interrupt-status"), read("interrupted-output"), persisted,
                          b"Anix-Exit-Code: 130" in reply.read_bytes().split(b"\n\n", 1)[0].splitlines()),
                         (b"130", b"", [], True))
