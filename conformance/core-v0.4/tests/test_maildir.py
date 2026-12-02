"""Exercise the public send/receive protocol using real processes and private Maildirs."""
from collections import deque
import concurrent.futures
from contextlib import contextmanager
from http.server import HTTPServer
import json
import os
from pathlib import Path
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from xml.etree import ElementTree

from test_history import text_frames, tool_frames
from tool_png import solid_png

sys.path.append(str(Path(__file__).resolve().parents[3] / "tests"))
from test_provider_dialects import AdapterHTTP, completion, sse


QUEUES = ("tmp", "new", "cur", "done")
ANSWER = "收到\n\n第二段\n"


def make_maildir(path):
    path.mkdir(mode=0o700)
    for name in QUEUES:
        (path / name).mkdir(mode=0o700)
    return path


def publish(maildir, name, headers, body):
    prefix = "".join(f"{key}: {value}\n" for key, value in headers.items())
    raw = (prefix + "\n" if prefix else "").encode() + body
    publish_raw(maildir, name, raw)


def publish_raw(maildir, name, raw):
    # The fixture plays an independent POSIX peer.
    tmp = maildir / "tmp" / name
    with tmp.open("wb") as stream:
        stream.write(raw)
        stream.flush()
        os.fsync(stream.fileno())
    tmp.rename(maildir / "new" / name)


def stage_recovery(maildir, name, message_id, body):
    publish(maildir, name, {"Anix-Message-Id": message_id}, body)
    (maildir / "new" / name).rename(maildir / "cur" / name)


def envelope(path):
    header, body = path.read_bytes().split(b"\n\n", 1)
    fields = dict(line.decode().split(": ", 1) for line in header.split(b"\n"))
    return fields, body


def single_mail_body(text):
    # The single-message batch in §4.3.3 permits either plain text or an input segment for one message.
    if not text.startswith("<input "):
        return text
    segment = ElementTree.fromstring(text)
    return (segment.text or "").removeprefix("\n").removesuffix("\n")


def entries(path):
    return sorted(item.name for item in path.iterdir())


def records(path):
    return [json.loads(line) for line in path.read_bytes().splitlines()]


class Maildir(unittest.TestCase):
    def setUp(self):
        # Keep AF_UNIX addresses below the macOS sun_path limit, including on CI.
        tmp = tempfile.TemporaryDirectory(dir=None if os.name == "nt" else "/tmp")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.inbox = self.root / "inbox"
        self.wal = self.root / "tree.wal"
        self.calls = self.root / "calls.jsonl"
        self.env = {"HOME": str(self.root), "XDG_RUNTIME_DIR": str(self.root / "run"),
                    "PATH": "/usr/bin:/bin"}
        if os.name == "nt":
            self.env.update(SystemRoot=os.environ["SystemRoot"], PATH=os.environ["PATH"], USERPROFILE=str(self.root),
                            TEMP=str(self.root), TMP=str(self.root))
        self.binary = os.environ["ANIX_RFC_BINARY"]

    def command(self, *args, data=b""):
        return subprocess.run([self.binary, *args], cwd=self.root, env=self.env, input=data,
                              capture_output=True, timeout=12)

    def waiter(self, body, timeout=8, *, stdout=subprocess.PIPE, launcher=()):
        child = subprocess.Popen([*launcher, self.binary, "send", self.inbox, "--wait", "--timeout", str(timeout), body],
                                 cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                 stdout=stdout, stderr=subprocess.PIPE)

        def reap():
            if child.poll() is None:
                child.kill()
            child.communicate(timeout=5)

        self.addCleanup(reap)
        return child

    def wait_for_messages(self, count):
        new = self.inbox / "new"
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            messages = list(new.iterdir()) if new.is_dir() else []
            if len(messages) == count:
                sent = {}
                for file in messages:
                    headers, body = envelope(file)
                    headers.setdefault("Anix-Message-Id", file.name)
                    sent[body] = headers
                return sent
            time.sleep(0.01)
        self.fail(f"expected {count} published messages in {new}")

    def configure_receiver(self):
        provider = self.root / "provider"
        # Snapshot the WAL and queues *inside* the Provider before it writes its first
        # response. This point cannot move past inference completion on a loaded runner.
        fixture = Path(__file__).resolve().parents[1] / "fixtures/maildir_provider.py"
        provider.write_text(f"#!{sys.executable}\n" + fixture.read_text())
        (self.root / "answer").write_text(ANSWER)
        provider.chmod(0o700)
        config = self.root / "config.toml"
        config.write_text(f'[defaults]\nprovider="mock"\nmodel="offline"\nshell="none"\n'
                          f'[providers.mock]\nbin="{provider}"\nmode="oneshot"\n')
        config.chmod(0o600)
        self.env["ANIX_CONFIG"] = str(config)
        (self.root / "case.agent").write_text("---\nname: mail-peer\n---\nTest fixture.")
        make_maildir(self.inbox)

    def receiver_args(self, *options, initial=(), context=None):
        return ("-q", "-c", self.wal if context is None else context, "--inbox", self.inbox, "--idle-timeout", "1",
                "--inbox-debounce-ms", "0", *options, "case.agent", "--", *initial)

    def receive(self, *options, initial=(), context=None):
        result = self.command(*self.receiver_args(*options, initial=initial, context=context))
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    @contextmanager
    def initial_provider_request(self, status):
        # Use the compiled adapter so Windows also exercises a native receiver. The
        # HTTP peer acknowledges the complete initial request before the sender starts.
        seen = threading.Event()
        release = threading.Event()

        def wait_for_publication():
            seen.set()
            if not release.wait(timeout=20):
                raise TimeoutError("initial Provider request was never released")

        def answer(text):
            return sse({"choices": [{"index": 0, "delta": {"content": text}}]}) + completion("openai-compat")

        with HTTPServer(("127.0.0.1", 0), AdapterHTTP) as server:
            first = answer("initial answer") if status == 200 else b'{"error":{"message":"initial failed"}}'
            server.replies = deque([(status, first, wait_for_publication), (200, answer("mail answer"), None)])
            server.requests = []
            server.request_headers = []
            self.env["ANIX_CONFIG"] = str(self.root / "config.toml")
            self.env["ANIX_PROVIDER_DIALECT"] = "openai-compat"
            config = Path(self.env["ANIX_CONFIG"])
            config.write_text('[defaults]\nprovider="openai-compat"\nmodel="offline"\nshell="none"\n'
                              '[providers.openai-compat]\nmode="oneshot"\napi_key_env=""\ntimeout_sec=30\n'
                              f'bin={json.dumps(os.environ["ANIX_RFC_PROVIDER"])}\n'
                              f'base_url="http://127.0.0.1:{server.server_port}/v1"\n')
            config.chmod(0o600)
            (self.root / "case.agent").write_text("Startup fixture")
            worker = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
            worker.start()
            try:
                argv = [self.binary, *self.receiver_args(initial=("initial input",))]
                with subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE) as receiver:
                    try:
                        self.assertTrue(seen.wait(timeout=10), "receiver did not send its initial request")
                        yield receiver, release, server.requests
                    finally:
                        release.set()
                        if receiver.poll() is None:
                            receiver.kill()
                        receiver.communicate(timeout=8)
            finally:
                server.shutdown()
                worker.join()

    def queue_budget_batch(self, body):
        waiter = self.waiter(body)
        sent = self.wait_for_messages(1)[body.encode()]
        peer = make_maildir(self.root / "peer-budget")
        publish(self.inbox, "peer-request", {"Anix-Message-Id": "peer-budget", "Anix-Reply-To": peer}, b"second request")
        return waiter, Path(sent["Anix-Reply-To"]), peer

    def queue_bad_reply_target(self):
        peer = make_maildir(self.root / "broken-peer")
        member = peer / "new"
        member.rmdir()
        member.write_bytes(b"occupied reply path")
        member.chmod(0o700)
        # This name sorts before the generated request names and the other independent peer.
        publish(self.inbox, "!broken", {"Anix-Message-Id": "bad-target", "Anix-Reply-To": peer}, b"broken route")
        return peer

    # RFC §4.3-64 — Maildir 根路径和四个子项必须为目录。已有普通文件的类型、字节和权限保持原样。
    # RFC §4.3-65 — 普通和同步发送都须在发布前拒绝坏布局。不得留下投递文件或私有回复队列。
    # RFC §5.4-15 — 目录布局遇到文件是发送 I/O 错误，两种入口均以 1 退出。
    def test_send_rejects_a_file_instead_of_any_required_maildir_directory(self):
        original = b"ordinary fixture file\n"
        for component in ("root", *QUEUES):
            for wait in (False, True):
                with self.subTest(component=component, wait=wait):
                    target = self.root / f"{component}-{wait}"
                    if component == "root":
                        existing = target
                    else:
                        make_maildir(target)
                        existing = target / component
                        existing.rmdir()
                    existing.write_bytes(original)
                    existing.chmod(0o640)
                    options = ("--wait", "--timeout", "1") if wait else ()
                    result = self.command("send", target, *options, "should not be published")
                    state = existing.lstat()
                    files = {queue: entries(target / queue) for queue in ("tmp", "new") if (target / queue).is_dir()}
                    private = list((self.root / "run/anix").glob("reply-*"))
                    observed_file = (stat.S_ISREG(state.st_mode), stat.S_IMODE(state.st_mode), existing.read_bytes())
                    # RFC-ASSERT §4.3-64, §4.3-65, §5.4-15
                    self.assertEqual((observed_file, result.returncode, result.stdout, any(files.values()), private),
                                     ((True, 0o640, original), 1, b"", False, []), (files, result.stderr))

    # RFC §4.3-01 — 空目录启动八个独立发送进程；所有子目录均为 0700，退出后完整消息只在 new 可见。
    # RFC §4.3-02 — 逐字节核对每份正文、头部分隔、可选来源与独立消息 ID，含空行、中文及尾换行。
    def test_concurrent_senders_publish_complete_distinct_envelopes(self):
        bodies = [f"信件 {i}\n\nAnix-From: part of body\n".encode() for i in range(8)]

        def send(body):
            return self.command("send", self.inbox, "--from", "peer", data=body)

        with concurrent.futures.ThreadPoolExecutor(max_workers=len(bodies)) as pool:
            results = list(pool.map(send, bodies))
        self.assertEqual([r.returncode for r in results], [0] * len(bodies), [r.stderr for r in results])
        modes = {q: stat.S_IMODE((self.inbox / q).stat().st_mode) for q in QUEUES}
        # RFC-ASSERT §4.3-01
        self.assertEqual((modes, [entries(self.inbox / q) for q in ("tmp", "cur", "done")]),
                         (dict.fromkeys(QUEUES, 0o700), [[], [], []]))
        files = list((self.inbox / "new").iterdir())
        messages = [envelope(file) for file in files]
        ids = [h.get("Anix-Message-Id", f.name) for f, (h, _) in zip(files, messages)]
        # RFC-ASSERT §4.3-02
        self.assertEqual((sorted(body for _, body in messages), {h.get("Anix-From") for h, _ in messages},
                          len(set(ids)), all(ids)), (sorted(bodies), {"peer"}, len(bodies), True))

    # RFC §4.3-03 — 两个并发 --wait 请求必须各自声明独立的 0700 回复目录。
    # RFC §4.3-43 — 请求头中的 Reply-To 是实际可投递的路径；两个对端分别按该字段回复。
    # RFC §4.3-04 — 先答第二个请求，检查两个调用各自的完整 stdout、远端退出码和目录清理。
    def test_waiters_receive_independent_replies_in_reverse_order(self):
        first = self.waiter("first")
        self.wait_for_messages(1)
        second = self.waiter("second")
        sent = self.wait_for_messages(2)
        first_dir, second_dir = [Path(sent[body]["Anix-Reply-To"]) for body in (b"first", b"second")]
        # RFC-ASSERT §4.3-03, §4.3-43
        self.assertEqual((first_dir != second_dir, stat.S_IMODE(first_dir.stat().st_mode),
                          stat.S_IMODE(second_dir.stat().st_mode)), (True, 0o700, 0o700))
        for name, path, child, code in [(b"second", second_dir, second, 75), (b"first", first_dir, first, 0)]:
            body = name + b"\n\n" + "回答\n".encode()
            publish(path, "independent-peer", {"Anix-In-Reply-To": sent[name]["Anix-Message-Id"],
                                               "Anix-Exit-Code": str(code)}, body)
            stdout, stderr = child.communicate(timeout=6)
            # RFC-ASSERT §4.3-04
            self.assertEqual((stdout, child.returncode, path.exists()), (body, code, False), stderr)

    # RFC §4.3-74 — 两位等待者各有私有队列。相同关联 ID 的草稿、cur 和 done 文件都不能当作新回信。
    # RFC §4.3-75 — 一位超时只清理自己的目录；另一位草稿补全并原子改名后，交付完整正文、对端状态并独立清理。
    def test_waiters_only_consume_published_replies_and_clean_their_own_queue(self):
        live = self.waiter("will publish", timeout=12)
        self.wait_for_messages(1)
        expiring = self.waiter("leave staged", timeout=2)
        requests = self.wait_for_messages(2)
        reply_dirs = {}
        for body, request in requests.items():
            reply = Path(request["Anix-Reply-To"])
            reply_dirs[body] = reply
            header = f'Anix-In-Reply-To: {request["Anix-Message-Id"]}\nAnix-Exit-Code: 75\n\n'.encode()
            (reply / "tmp/draft").write_bytes(header + b"first part")
            for directory in ("cur", "done"):
                (reply / directory / "other").write_bytes(header + directory.encode())

        active = reply_dirs[b"will publish"]
        timed_out = reply_dirs[b"leave staged"]
        stdout, stderr = expiring.communicate(timeout=6)
        # RFC-ASSERT §4.3-74
        self.assertEqual((expiring.returncode, stdout, timed_out.exists(), live.poll(),
                          entries(active / "new"), entries(active / "tmp")), (124, b"", False, None, [], ["draft"]), stderr)
        draft = active / "tmp/draft"
        tail = "\n第二段\n".encode()
        with draft.open("ab") as staged:
            staged.write(tail)
            staged.flush()
            os.fsync(staged.fileno())
        draft.rename(active / "new/published")
        output, diagnostic = live.communicate(timeout=6)
        # RFC-ASSERT §4.3-75
        self.assertEqual((live.returncode, output, active.exists(), len(entries(self.inbox / "new"))),
                         (75, b"first part" + tail, False, 2), diagnostic)

    # RFC §5.4-16 — 对端返回 0 时，本地复制遇到 EFBIG 应退出 1。空回复可在满文件上成功，恰好写满时仍透传远端 75。
    # RFC §4.3-76 — 查看外部实际写入的字节和私有目录；短写允许保留已写前缀，部分交付不能报告成功。
    def test_waiter_reports_an_io_error_when_its_output_file_cannot_fit_the_reply(self):
        limit = 8192
        # Limit only the client. Its small request can be published normally; the independent peer can send any reply.
        setup = ("import os, resource, signal, sys\n"
                 f"resource.setrlimit(resource.RLIMIT_FSIZE, ({limit}, resource.getrlimit(resource.RLIMIT_FSIZE)[1]))\n"
                 "signal.signal(signal.SIGXFSZ, signal.SIG_IGN)\n"
                 "os.execv(sys.argv[1], sys.argv[1:])\n")
        cases = (("exact fit", b"P" * (limit - 4), b"tail", 75),
                 ("empty at limit", b"P" * limit, b"", 0),
                 ("partial write", b"", b"W" * (limit + 17), 0),
                 ("flush at limit", b"P" * limit, b"tail", 0))
        for n, (name, prefix, body, code) in enumerate(cases, 1):
            with self.subTest(case=name):
                output = self.root / "waiter-output"
                output.write_bytes(prefix)
                with output.open("ab") as sink:
                    child = self.waiter(name, stdout=sink, launcher=(sys.executable, "-c", setup))
                    request = self.wait_for_messages(n)[name.encode()]
                    directory = Path(request["Anix-Reply-To"])
                    publish(directory, "remote", {"Anix-In-Reply-To": request["Anix-Message-Id"],
                                                  "Anix-Exit-Code": str(code)}, body)
                    _, stderr = child.communicate(timeout=6)
                complete = len(prefix) + len(body) <= limit
                actual = output.read_bytes()
                # RFC-ASSERT §4.3-76
                self.assertTrue(not directory.exists() and actual.startswith(prefix) and
                                (actual == prefix + body if complete else
                                 len(actual) <= limit and body.startswith(actual[len(prefix):])),
                                (name, directory.exists(), len(actual)))
                # RFC-ASSERT §5.4-16
                self.assertEqual(child.returncode, code if complete else 1,
                                 (name, len(body), len(actual) - len(prefix), stderr))

    # RFC §4.3-58 — 七个并发等待方逐个收到标准退出码和原始正文；核对空正文、首尾空白、CRLF、头样文本与 U+0000。
    def test_waiters_forward_every_standard_remote_exit_code_and_preserve_reply_bytes(self):
        payloads = {
            0: b"",
            1: "\n\n\t出错 \r\n\n".encode(),
            2: b"without a final newline",
            75: b"\nAnix-Exit-Code: 0\n\nbody",
            124: b"REMOTE timeout\n",
            130: "中断\x00正文".encode(),
            143: b"  shutdown\n\n",
        }
        waiters = {status: self.waiter(f"remote-{status}", timeout=12) for status in payloads}
        requests = self.wait_for_messages(len(waiters))
        for status in reversed(payloads):
            with self.subTest(status=status):
                request = requests[f"remote-{status}".encode()]
                reply_dir = Path(request["Anix-Reply-To"])
                expected = payloads[status]
                publish(reply_dir, "remote-reply", {"Anix-In-Reply-To": request["Anix-Message-Id"],
                                                     "Anix-Exit-Code": str(status)}, expected)
                child = waiters[status]
                stdout, stderr = child.communicate(timeout=6)
                # RFC-ASSERT §4.3-58
                self.assertEqual((child.returncode, stdout, reply_dir.exists()), (status, expected, False), stderr)

    # RFC §4.3-68 — 独立对端写入信封后，等待方逐字转发正文。覆盖 UTF-8、NUL、非法字节与截断的编码序列。
    def test_waiter_preserves_arbitrary_reply_bytes_from_an_independent_peer(self):
        payloads = (
            ("utf8", "正文\x00\r\n\nAnix-Exit-Code: 75\n".encode()),
            ("octets", bytes(range(256))),
            ("short-tail", b"body\n\n\xe4\xb8"),
        )
        waiters = {name: self.waiter(name, timeout=12) for name, _ in payloads}
        requests = self.wait_for_messages(len(waiters))
        for name, payload in payloads:
            with self.subTest(payload=name):
                request = requests[name.encode()]
                reply_dir = Path(request["Anix-Reply-To"])
                publish(reply_dir, "from-peer", {"Anix-In-Reply-To": request["Anix-Message-Id"],
                                                 "Anix-Exit-Code": "0"}, payload)
                child = waiters[name]
                stdout, stderr = child.communicate(timeout=6)
                # RFC-ASSERT §4.3-68
                self.assertEqual((child.returncode, stdout, reply_dir.exists()), (0, payload, False), stderr)

    # RFC §3.1-24 — --timeout 只能用于 --wait，非法秒数在建立同步会话前拒绝。
    # RFC §5.4-06 — 参数校验返回 2，诊断写 stderr，目标和私有回复目录均未创建。
    def test_invalid_send_timeout_stops_before_creating_either_maildir(self):
        for options in (("--timeout", "1"), ("--wait", "--timeout=-1"), ("--wait", "--timeout", "1.5")):
            with self.subTest(options=options):
                result = self.command("send", self.inbox, *options, "offline message")
                # RFC-ASSERT §3.1-24, §5.4-06
                self.assertEqual((result.returncode, result.stdout, bool(result.stderr),
                                  self.inbox.exists(), (self.root / "run").exists()),
                                 (2, b"", True, False, False), result.stderr)

    # RFC §4.3-59 — 超大秒数若获准发布，等待方仍须正常接收对端回信。若不支持该值，拒绝应先于发布。
    def test_large_wait_timeout_is_handled_before_publishing_a_request(self):
        child = self.waiter("large timeout probe", timeout=2**64 - 1)
        new = self.inbox / "new"
        deadline = time.monotonic() + 6
        while child.poll() is None and time.monotonic() < deadline:
            if new.is_dir() and entries(new):
                break
            time.sleep(0.01)

        requests = list(new.iterdir()) if new.is_dir() else []
        expected = b"remote reply under a large deadline\n"
        if requests:
            request, = requests
            headers, _ = envelope(request)
            reply_dir = Path(headers["Anix-Reply-To"])
            try:
                publish(reply_dir, "remote-reply", {"Anix-In-Reply-To": headers["Anix-Message-Id"],
                                                     "Anix-Exit-Code": "75"}, expected)
            except FileNotFoundError:
                # The client may already have exited and removed its queue.
                pass
        stdout, stderr = child.communicate(timeout=6)
        reply_dirs = list((self.root / "run/anix").glob("reply-*"))
        # RFC-ASSERT §4.3-59
        self.assertEqual((child.returncode, stdout, reply_dirs), (75, expected, []) if requests else (2, b"", []),
                         stderr)

    # RFC §4.3-35 — 替换了已登记的回复目录后，等待方仍发现替换目录的完整应答，输出和状态保持准确。
    def test_waiter_rescans_replaced_reply_new_directory(self):
        body = b"request backed by an independent peer"
        child = self.waiter(body.decode())
        headers = self.wait_for_messages(1)[body]
        reply = Path(headers["Anix-Reply-To"])
        new = reply / "new"
        new.rename(reply / "old-watched-dir")
        new.mkdir(mode=0o700)
        expected = "来自替换目录\n第二段\n".encode()
        publish(reply, "independent-reply", {"Anix-In-Reply-To": headers["Anix-Message-Id"],
                                           "Anix-Exit-Code": "75"}, expected)
        stdout, stderr = child.communicate(timeout=7)
        # RFC-ASSERT §4.3-35
        self.assertEqual((stdout, child.returncode, reply.exists(), len(entries(self.inbox / "new"))),
                         (expected, 75, False, 1), stderr)

    # RFC §4.3-05 — 无接收端时，发送方在等待期限后退出 124、清理私有回复目录，原始投递仍在 new。
    def test_wait_timeout_cleans_reply_directory_and_preserves_request(self):
        before = time.monotonic()
        child = self.waiter("unanswered", timeout=1)
        sent = self.wait_for_messages(1)
        reply_dir = Path(sent[b"unanswered"]["Anix-Reply-To"])
        stdout, stderr = child.communicate(timeout=6)
        # RFC-ASSERT §4.3-05
        self.assertEqual((child.returncode, stdout, reply_dir.exists(), time.monotonic() - before >= 1,
                          len(entries(self.inbox / "new"))), (124, b"", False, True, 1), stderr)

    # RFC §4.3-60 — 一个等待方先超时清理，再启动真实收件端；仍处理其已投递的请求，且向同批活跃等待方回复。
    def test_expired_waiter_does_not_block_another_reply_or_recreate_its_directory(self):
        self.configure_receiver()
        expired = self.waiter("expired request", timeout=1)
        sent = self.wait_for_messages(1)
        expired_dir = Path(sent[b"expired request"]["Anix-Reply-To"])
        early_stdout, early_stderr = expired.communicate(timeout=6)
        # RFC-ASSERT §4.3-60
        self.assertEqual((expired.returncode, early_stdout, expired_dir.exists()), (124, b"", False), early_stderr)

        live = self.waiter("live request")
        sent = self.wait_for_messages(2)
        live_dir = Path(sent[b"live request"]["Anix-Reply-To"])
        delivered = self.receive()
        stdout, stderr = live.communicate(timeout=6)
        calls = records(self.calls)
        batch_ids = [row["message_ids"] for row in records(self.wal) if row.get("message_ids")]
        # RFC-ASSERT §4.3-60
        self.assertEqual((len(calls), len(batch_ids), set(batch_ids[0]), len(entries(self.inbox / "done"))),
                         (1, 1, {request["Anix-Message-Id"] for request in sent.values()}, 2))
        # RFC-ASSERT §4.3-60
        self.assertEqual((live.returncode, stdout, delivered, live_dir.exists(), expired_dir.exists()),
                         (0, ANSWER.encode(), ANSWER.encode(), False, False), stderr)

    # RFC §4.3-66 — 第一封回信的 new 路径不可用。后续真实等待者和独立对端仍分别获得当轮正文与状态。
    # RFC §8.4-36 — 与故障路径对应的 warning 先于 cycle_end，成功周期的消息 ID、叶和 WAL 保持一致。
    def test_bad_reply_target_leaves_the_rest_of_the_committed_batch_deliverable(self):
        self.configure_receiver()
        broken = self.queue_bad_reply_target()
        client = self.waiter("live waiter", timeout=10)
        sent = self.wait_for_messages(2)[b"live waiter"]
        observer = make_maildir(self.root / "peer-observer")
        publish(self.inbox, "~observer", {"Anix-Message-Id": "observer", "Anix-Reply-To": observer}, b"independent peer")
        claimed_names = entries(self.inbox / "new")
        trace = self.root / "trace.jsonl"
        with trace.open("wb") as sink:
            options = self.receiver_args(f"--trace-fd={sink.fileno()}")
            receiver = subprocess.run([self.binary, *options], cwd=self.root, env=self.env, input=b"",
                                      capture_output=True, pass_fds=(sink.fileno(),), timeout=12)
        delivered, stderr = client.communicate(timeout=6)
        reply, = (observer / "new").iterdir()
        headers, body = envelope(reply)
        # RFC-ASSERT §4.3-66
        self.assertEqual((receiver.returncode, receiver.stdout, client.returncode, delivered,
                          Path(sent["Anix-Reply-To"]).exists(), headers.get("Anix-In-Reply-To"),
                          headers.get("Anix-Exit-Code"), body, (broken / "new").read_bytes(), entries(broken / "tmp")),
                         (0, ANSWER.encode(), 0, ANSWER.encode(), False, "observer", "0", ANSWER.encode(),
                          b"occupied reply path", []), (receiver.stderr, stderr))
        events = records(trace)
        warning = [i for i, row in enumerate(events)
                   if row["type"] == "warning" and str(broken) in row.get("message", "")]
        (end_index, end), = [(i, row) for i, row in enumerate(events) if row["type"] == "cycle_end"]
        wal = records(self.wal)
        user, = [row for row in wal if row.get("message_ids")]
        assistant, = [row for row in wal if row.get("role") == "assistant"]
        expected_ids = ["bad-target", sent["Anix-Message-Id"], "observer"]
        # RFC-ASSERT §8.4-36
        self.assertEqual((len(warning), all(i < end_index for i in warning), end["exit_code"], end["message_ids"],
                          end["leaf_id"], user["message_ids"], assistant["text"], entries(self.inbox / "done")),
                         (1, True, 0, expected_ids, assistant["id"], expected_ids, ANSWER, claimed_names))

    # RFC §5.4-03 — 发布后等答复时发送 SIGINT 或 SIGTERM，分别以 130 或 143 退出。
    # RFC §4.3-28 — 被打断的等待不会撤回原始独立投递，且回复目录在进程退出时清理。
    def test_interrupted_wait_cleans_the_reply_queue_and_preserves_the_request(self):
        for sig in (signal.SIGINT, signal.SIGTERM):
            with self.subTest(signal=sig.name):
                child = self.waiter(sig.name)
                sent = self.wait_for_messages(1)
                reply_dir = Path(sent[sig.name.encode()]["Anix-Reply-To"])
                file, = (self.inbox / "new").iterdir()
                raw = file.read_bytes()
                child.send_signal(sig)
                stdout, stderr = child.communicate(timeout=6)
                # RFC-ASSERT §5.4-03
                self.assertEqual((child.returncode, stdout), (128 + sig.value, b""), stderr)
                # RFC-ASSERT §4.3-28
                self.assertEqual((reply_dir.exists(), file.read_bytes()), (False, raw))
                file.unlink()

    # RFC §4.1-04 — 三种静态契约分别交付 Provider 文本、真实 ANIX_OUT 字节或空内容。
    # RFC §4.3-29 — 用真实异步等待方核对同步应答逐字等于该轮 stdout，且准确匹配请求 ID。
    # RFC §3.1-15 — CLI -o 的三种模式分别决定真实 stdout 与同步答复内容。
    def test_wait_replies_contain_only_the_current_cycle_fd_one_delivery(self):
        self.configure_receiver()
        for mode, expected in (("reply", ANSWER.encode()), ("explicit", "工件\n\n".encode()), ("none", b"")):
            with self.subTest(mode=mode):
                args = ["-o", mode]
                script = self.root / "tool-command"
                if mode == "explicit":
                    script.write_text('printf "工件\\n\\n" > "$ANIX_OUT"')
                    args.extend(("--shell", "/bin/sh"))
                else:
                    script.unlink(missing_ok=True)
                waiter = self.waiter(mode)
                sent = self.wait_for_messages(1)
                headers = sent[mode.encode()]
                reply_dir = Path(headers["Anix-Reply-To"])
                output = self.receive(*args)
                reply, stderr = waiter.communicate(timeout=6)
                # RFC-ASSERT §4.1-04, §3.1-15
                self.assertEqual(output, expected)
                # RFC-ASSERT §4.3-29
                self.assertEqual((reply, waiter.returncode, reply_dir.exists()), (expected, 0, False), stderr)
                user = [node for node in records(self.wal) if node.get("message_ids")][-1]
                # RFC-ASSERT §4.3-29
                self.assertEqual(user["message_ids"], [headers["Anix-Message-Id"]])

    # RFC §4.1-19 — pipe 与 raw PTY 对比，直接流式和按轮缓冲两种 reply 路径都只在非空且无 LF 的终端输出补 LF。
    # RFC §4.3-77 — 同一批次的独立回信文件和真实 send --wait stdout 都应等于收件进程实际 fd 1 的字节。
    def test_maildir_reply_matches_the_bytes_delivered_to_the_receivers_terminal(self):
        import pty
        import tty
        from test_io import pty_bytes

        self.configure_receiver()
        peer = make_maildir(self.root / "peer-terminal")
        for shell in ("none", "/bin/sh"):
            for terminal, answer in ((False, "末行"), (True, "末行\n"), (True, "末行")):
                with self.subTest(shell=shell, tty=terminal, answer=answer):
                    (self.root / "answer").write_text(answer)
                    waiter = self.waiter("check terminal delivery")
                    request = self.wait_for_messages(1)[b"check terminal delivery"]
                    request_id = request["Anix-Message-Id"]
                    publish(self.inbox, request_id, {"Anix-Message-Id": "peer-" + request_id, "Anix-Reply-To": peer},
                            b"independent observer")
                    argv = self.receiver_args("--shell", shell, context="")
                    if terminal:
                        master, slave = pty.openpty()
                        with os.fdopen(master, "rb", buffering=0) as reader, os.fdopen(slave, "wb", buffering=0) as writer:
                            tty.setraw(writer.fileno())
                            result = subprocess.run([self.binary, *argv], cwd=self.root, env=self.env,
                                                    stdin=subprocess.DEVNULL, stdout=writer, stderr=subprocess.PIPE, timeout=8)
                            delivered = pty_bytes(reader.fileno())
                    else:
                        result = self.command(*argv)
                        delivered = result.stdout
                    wait_output, stderr = waiter.communicate(timeout=6)
                    reply, = (peer / "new").iterdir()
                    header, body = envelope(reply)
                    reply.unlink()
                    expected = answer.encode()
                    if terminal and expected and not expected.endswith(b"\n"):
                        expected += b"\n"
                    # RFC-ASSERT §4.1-19
                    self.assertEqual((result.returncode, delivered), (0, expected), result.stderr)
                    # RFC-ASSERT §4.3-77
                    self.assertEqual((header["Anix-In-Reply-To"], header["Anix-Exit-Code"], body, wait_output,
                                      waiter.returncode, Path(request["Anix-Reply-To"]).exists()),
                                     ("peer-" + request_id, "0", delivered, delivered, 0, False), stderr)

    # RFC §4.3-78 — 合法 UTF-8 正文跨工具拆开一个汉字，总计超过 1 MiB；同轮及跨轮的多个工具都须按序为该批次产生一份完整回信。
    def test_explicit_reply_combines_tool_fragments_before_decoding_the_cycle_body(self):
        self.configure_receiver()
        provider = self.root / "provider"
        fixture = Path(__file__).resolve().parents[1] / "fixtures/ir_provider.py"
        provider.write_text(f"#!{sys.executable}\n" + fixture.read_text())
        snow = "雪".encode()
        left, right = b"A" * 600_000 + snow[:1], snow[1:] + b"B" * 600_000 + b"END"
        (self.root / "left").write_bytes(left)
        (self.root / "right").write_bytes(right)
        expected = left + right
        for same_round in (True, False):
            with self.subTest(same_provider_round=same_round):
                calls = self.root / "provider.jsonl"
                calls.unlink(missing_ok=True)
                first = tool_frames('cat left > "$ANIX_OUT"', "left-tool")
                second = tool_frames('cat right > "$ANIX_OUT"', "right-tool")
                rounds = [[first[0], *second]] if same_round else [first, second]
                rounds.append(text_frames("final assistant reply"))
                (self.root / "responses.json").write_text(json.dumps(rounds))
                waiter = self.waiter("split output")
                request = self.wait_for_messages(1)[b"split output"]
                stdout = self.receive("-o", "explicit", "--shell", "/bin/sh", "--no-compact", context="")
                reply, stderr = waiter.communicate(timeout=6)
                observed = records(calls)
                tool_ids = [row["tool_call_id"] for row in observed[-1]["ir"] if row.get("role") == "tool"]
                self.assertEqual((len(observed), tool_ids), (len(rounds), ["left-tool", "right-tool"]))
                # RFC-ASSERT §4.3-78
                self.assertEqual((stdout == expected, reply == stdout, waiter.returncode, Path(request["Anix-Reply-To"]).exists()),
                                 (True, True, 0, False), (len(stdout), len(reply), stderr))

    # RFC §5.1-23 — 禁用压缩的批次超过上下文硬上限时，真实 Provider 不接到任何请求。
    # RFC §4.3-53 — 无推理的失败批次仍答复所有等待方，独立对端取得正确的请求 ID 与状态。
    # RFC §4.3-67 — 同批第一个回信目标损坏时，剩余真实等待者和独立对端仍得到预算耗尽的状态。
    # RFC §5.4-02 — 同步客户端取得对端的 124，另一独立邮箱中的回信证明该状态来自收件端。
    def test_hard_context_budget_replies_to_each_maildir_sender_before_any_provider_call(self):
        self.configure_receiver()
        waiter, reply_dir, peer = self.queue_budget_batch("字" * 1200)
        broken = self.queue_bad_reply_target()
        rejected = self.command(*self.receiver_args("--max-tokens", "1024", "--no-compact"))
        reply, stderr = waiter.communicate(timeout=6)
        response, = list((peer / "new").iterdir())
        headers, body = envelope(response)
        # RFC-ASSERT §5.1-23, §5.4-02
        self.assertEqual((rejected.returncode, self.calls.exists(), rejected.stdout), (124, False, b""), rejected.stderr)
        # RFC-ASSERT §4.3-53, §4.3-67, §5.4-02
        self.assertEqual((waiter.returncode, reply, reply_dir.exists(), headers["Anix-In-Reply-To"],
                          headers["Anix-Exit-Code"], body, (broken / "new").read_bytes(), entries(broken / "tmp")),
                         (124, b"", False, "peer-budget", "124", b"", b"occupied reply path", []), stderr)

    # RFC §4.3-54 — 工具已经向 explicit stdout 交付多字节正文；随后轮数耗尽的同步应答仍须逐字携带该轮交付。
    # RFC §5.4-02 — 确认只调用一次 Provider，两个同步对端均收到收件端报告的预算退出码。
    def test_turn_budget_maildir_reply_contains_explicit_bytes_already_delivered(self):
        self.configure_receiver()
        payload = "已交付\n\n第二段"
        (self.root / "tool-command").write_text(f'printf "%s" "{payload}" > "$ANIX_OUT"')
        waiter, reply_dir, peer = self.queue_budget_batch("tool before turn limit")
        limited = self.command(*self.receiver_args("-o", "explicit", "--shell", "/bin/sh",
                                                  "--max-turns", "1", "--no-compact"))
        reply, stderr = waiter.communicate(timeout=6)
        response, = list((peer / "new").iterdir())
        headers, body = envelope(response)
        # RFC-ASSERT §5.4-02
        self.assertEqual((limited.returncode, waiter.returncode, len(records(self.calls)), reply_dir.exists(),
                          headers["Anix-In-Reply-To"], headers["Anix-Exit-Code"]),
                         (124, 124, 1, False, "peer-budget", "124"), stderr)
        # RFC-ASSERT §4.3-54
        self.assertEqual((limited.stdout, reply, body), (payload.encode(),) * 3)

    # RFC §4.3-55 — 在 1 MiB 两侧及等值处逐字核对同步应答与 fd 1。跨边界的三字节字符和尾标记能区分截断与替换。
    def test_successful_maildir_reply_preserves_explicit_payload_past_one_mib(self):
        self.configure_receiver()
        payload_file = self.root / "payload"
        (self.root / "tool-command").write_text('cat payload > "$ANIX_OUT"')
        boundary = 1 << 20
        for payload in (b"A" * (boundary - 1), b"B" * boundary, b"C" * boundary + b"!",
                        b"D" * (boundary - 2) + "尾\nEND".encode()):
            with self.subTest(size=len(payload)):
                payload_file.write_bytes(payload)
                waiter = self.waiter("deliver large explicit output")
                self.wait_for_messages(1)
                self.wal.unlink(missing_ok=True)
                output = self.receive("-o", "explicit", "--shell", "/bin/sh", "--no-compact")
                reply, stderr = waiter.communicate(timeout=6)
                # RFC-ASSERT §4.3-55
                self.assertEqual((waiter.returncode, len(output), output[-12:]), (0, len(payload), payload[-12:]), stderr)
                # RFC-ASSERT §4.3-55
                self.assertTrue(reply == output == payload,
                                f"stdout={len(output)}, reply={len(reply)}, tail={reply[-12:]!r}")

    # RFC §4.1-14 — 真实工具只通过 ANIX_OUT 交付全部 256 种八位字节，收件进程 fd 1 必须按原样输出。
    # RFC §4.3-69 — 独立对端直接读回信文件，关联 ID 与状态正确，信封正文等于已交付的原始字节。
    def test_maildir_receiver_publishes_the_original_explicit_bytes_to_the_reply_queue(self):
        self.configure_receiver()
        (self.root / "tool-command").write_text('cat payload > "$ANIX_OUT"')
        for index, payload in enumerate(("工件\x00\r\n\n".encode(), bytes(range(256)))):
            with self.subTest(size=len(payload)):
                (self.root / "payload").write_bytes(payload)
                peer = make_maildir(self.root / f"peer-{index}")
                request_id = f"artifact-{index}"
                publish(self.inbox, request_id, {"Anix-Message-Id": request_id, "Anix-Reply-To": peer}, b"output artifact")
                output = self.receive("-o", "explicit", "--shell", "/bin/sh", "--no-compact")
                # RFC-ASSERT §4.1-14
                self.assertEqual(output, payload)
                published, = (peer / "new").iterdir()
                headers, body = envelope(published)
                # RFC-ASSERT §4.3-69
                self.assertEqual((headers["Anix-In-Reply-To"], headers["Anix-Exit-Code"], body),
                                 (request_id, "0", output))

    # RFC §4.3-06 — 故意逆序投递，首轮先提交 CLI 输入；下一轮只出现一条按 ASCII 顺序拼合的用户消息。
    # RFC §4.3-07 — 纯文本与缺失 Message-Id 的头部使用文件名；正文里的 Anix-* 行不应当作头部丢弃。
    # RFC §4.3-41 — 纯文本和带头部的两种格式可在同一批次混用，保留正文和显式或回退 ID。
    # RFC §4.3-08 — 同一批的两个应答都要携带原 ID、该轮 fd 1 的完整内容和状态；初始轮输出不得混入。
    # RFC §4.3-12 — 首轮 Provider 仍可看到预置的三封 new/ 信件，批次 Provider 已可看到提交的首轮助手节点。
    # RFC §3.1-19 — 通过 --inbox 启动收件者，首轮位置输入在队列信件之前处理并提交。
    def test_initial_turn_then_one_sorted_batch_with_replies_to_each_peer(self):
        self.configure_receiver()
        peers = [make_maildir(self.root / f"peer-{n}") for n in range(2)]
        plain = "plain-middle\nAnix-From: body\n\n继续"
        publish(self.inbox, "c", {"Anix-Reply-To": peers[1]}, b"last-piece")
        publish(self.inbox, "B", {}, plain.encode())
        publish(self.inbox, "A", {"Anix-Message-Id": "peer-id", "Anix-Reply-To": peers[0]}, b"first-piece")
        output = self.receive(initial=["initial-only"])
        calls = records(self.calls)
        turns = [[r["text"] for r in c["request"] if r.get("role") == "user"] for c in calls]
        first, batch = turns
        initial_replies = [r["text"] for r in calls[1]["wal"] if r.get("role") == "assistant"]
        # RFC-ASSERT §4.3-12, §3.1-19
        self.assertEqual((calls[0]["queues"]["new"], initial_replies), (["A", "B", "c"], [ANSWER]))
        self.assertEqual(len(batch), 2)
        text = batch[-1]
        # RFC-ASSERT §4.3-06
        self.assertEqual((first, batch[:-1], [text.count(s) for s in ("first-piece", plain, "last-piece")],
                          sorted(("first-piece", plain, "last-piece"), key=text.index)),
                         (["initial-only"], ["initial-only"], [1, 1, 1], ["first-piece", plain, "last-piece"]))
        users = [r for r in records(self.wal) if r.get("role") == "user"]
        # RFC-ASSERT §4.3-07, §4.3-41
        self.assertEqual((sorted(users[-1]["message_ids"]), plain in users[-1]["text"]),
                         (["B", "c", "peer-id"], True))
        replies = [envelope(next_file) for peer in peers for next_file in (peer / "new").iterdir()]
        # RFC-ASSERT §4.3-08
        self.assertEqual((output, [(h["Anix-In-Reply-To"], h["Anix-Exit-Code"], b) for h, b in replies]),
                         (ANSWER.encode() * 2, [(i, "0", ANSWER.encode()) for i in ("peer-id", "c")]))
        self.assertEqual(entries(self.inbox / "done"), ["A", "B", "c"])

    # RFC §4.3-79 — 未预建队列，初始请求已抵达 Provider 但尚未返回时启动 send --wait；邮件应留在 new，等待方不能提前得到首轮正文。
    # RFC §4.3-80 — 放行后以实际两次上游请求、WAL、归档以及两进程的 stdout 对照，确认新信只触发其自己的应答。
    def test_waiter_publishes_during_initial_inference_and_receives_only_the_later_cycle(self):
        self.assertFalse(self.inbox.exists())
        with self.initial_provider_request(200) as (receiver, release, requests):
            waiter = self.waiter("queued input", timeout=30)
            sent = self.wait_for_messages(1)[b"queued input"]
            name, = entries(self.inbox / "new")
            raw = (self.inbox / "new" / name).read_bytes()
            reply_dir = Path(sent["Anix-Reply-To"])
            # RFC-ASSERT §4.3-79
            self.assertEqual((waiter.poll(), entries(reply_dir / "new"), entries(self.inbox / "cur"),
                              entries(self.inbox / "done"), len(requests),
                              [i for row in records(self.wal) for i in row.get("message_ids", [])]),
                             (None, [], [], [], 1, []))
            release.set()
            stdout, stderr = receiver.communicate(timeout=12)
            reply, error = waiter.communicate(timeout=8)
        users = [[m["content"] for m in call["messages"] if m["role"] == "user"] for call in requests]
        nodes = [row for row in records(self.wal) if row.get("role") in ("user", "assistant")]
        mail_text = nodes[2]["text"]
        # RFC-ASSERT §4.3-80
        self.assertEqual((users, single_mail_body(mail_text)),
                         ([["initial input"], ["initial input", mail_text]], "queued input"))
        # RFC-ASSERT §4.3-80
        self.assertEqual([(row["role"], row["text"], row.get("message_ids", [])) for row in nodes],
                         [("user", "initial input", []), ("assistant", "initial answer", []),
                          ("user", mail_text, [sent["Anix-Message-Id"]]), ("assistant", "mail answer", [])])
        # RFC-ASSERT §4.3-80
        self.assertEqual((receiver.returncode, stdout, waiter.returncode, reply, reply_dir.exists()),
                         (0, b"initial answermail answer", 0, b"mail answer", False), (stderr, error))
        # RFC-ASSERT §4.3-80
        self.assertEqual((entries(self.inbox / "new"), entries(self.inbox / "done"),
                          (self.inbox / "done" / name).read_bytes()), ([], [name], raw))

    # RFC §4.3-81 — 初始 Provider 请求失败时，另一进程已经发布的邮件仍在 new；WAL 尚无该 ID，等待方仍未收到回信。
    # RFC §4.3-82 — 用同一个 WAL 和 inbox 重启接收端，原等待方收到一次成功结果；归档字节与原信一致且 WAL 只提交一次该 ID。
    def test_failed_initial_inference_leaves_the_published_request_for_restart(self):
        self.assertFalse(self.inbox.exists())
        with self.initial_provider_request(400) as (receiver, release, requests):
            waiter = self.waiter("survives restart", timeout=30)
            sent = self.wait_for_messages(1)[b"survives restart"]
            name, = entries(self.inbox / "new")
            raw = (self.inbox / "new" / name).read_bytes()
            reply_dir = Path(sent["Anix-Reply-To"])
            release.set()
            _, failure = receiver.communicate(timeout=10)
            # RFC-ASSERT §4.3-81
            self.assertEqual((receiver.returncode, len(requests), waiter.poll(), entries(reply_dir / "new"),
                              entries(self.inbox / "new"), entries(self.inbox / "cur"), entries(self.inbox / "done"),
                              (self.inbox / "new" / name).read_bytes(),
                              [i for row in records(self.wal) for i in row.get("message_ids", [])]),
                             (1, 1, None, [], [name], [], [], raw, []), failure)
            prefix = self.wal.read_bytes()
            resumed = self.command(*self.receiver_args())
            reply, error = waiter.communicate(timeout=8)
        users = [single_mail_body(m["content"]) for m in requests[-1]["messages"] if m["role"] == "user"]
        # RFC-ASSERT §4.3-82
        self.assertEqual((resumed.returncode, resumed.stdout, waiter.returncode, reply, reply_dir.exists()),
                         (0, b"mail answer", 0, b"mail answer", False), (resumed.stderr, error))
        # RFC-ASSERT §4.3-82
        self.assertEqual((len(requests), users.count("survives restart"), self.wal.read_bytes().startswith(prefix),
                          [i for row in records(self.wal) for i in row.get("message_ids", [])]),
                         (2, 1, True, [sent["Anix-Message-Id"]]))
        # RFC-ASSERT §4.3-82
        self.assertEqual((entries(self.inbox / "new"), entries(self.inbox / "done"),
                          (self.inbox / "done" / name).read_bytes()), ([], [name], raw))

    # RFC §4.3-36 — 参数、stdin、额外 FD 合为首轮。真正的 cur 恢复批次随后运行，最后才领新信。
    # RFC §4.3-37 — cur 中两封未提交信按 ASCII 顺序合为一轮，后到的新信独立提交。
    # RFC §4.3-47 — 实际 --inbox 指定的同一队列在兼有初始输入时也会开始接收并提交后续事件。
    # RFC §1.2-06 — 同一个 Agent 文件、WAL 与 Maildir 进程实际经历启动、恢复和后续收件三个阶段。
    # RFC §1.4-05 — 同一 Maildir 启动恢复与新信分批进入 WAL，按各自 ID 提交并最终归档。
    def test_initial_multiplexed_input_commits_before_cur_recovery_and_new_mail(self):
        self.configure_receiver()
        (self.root / "four").write_bytes("四号描述符".encode())
        (self.root / "nine").write_bytes(b"last descriptor")
        stage_recovery(self.inbox, "z-cur", "second-cur", b"cur second")
        stage_recovery(self.inbox, "a-cur", "first-cur", b"cur first")
        publish(self.inbox, "b-new", {"Anix-Message-Id": "new-id"}, b"the new mail")
        launch = 'exec "$@" 9<nine 4<four'
        result = subprocess.run(["/bin/sh", "-c", launch, "fixture", self.binary,
                                 *self.receiver_args(initial=("arguments",))],
                                cwd=self.root, env=self.env, input="标准输入".encode(),
                                capture_output=True, timeout=12)
        self.assertEqual(result.returncode, 0, result.stderr)
        initial, recovery, new = records(self.calls)
        text, = [r["text"] for r in initial["request"] if r.get("role") == "user"]
        # RFC-ASSERT §4.3-36
        self.assertEqual((text, initial["queues"]["cur"], initial["queues"]["new"],
                          [r["text"] for r in recovery["wal"] if r.get("role") == "assistant"]),
                         ('arguments\n\n标准输入\n\n<input fd="4">\n四号描述符\n</input>'
                          '\n\n<input fd="9">\nlast descriptor\n</input>',
                          ["a-cur", "z-cur"], ["b-new"], [ANSWER]))
        recovery_input = [r["text"] for r in recovery["request"] if r.get("role") == "user"][-1]
        new_input = [r["text"] for r in new["request"] if r.get("role") == "user"][-1]
        committed = [r["message_ids"] for r in records(self.wal) if r.get("message_ids")]
        # RFC-ASSERT §4.3-37, §4.3-47, §1.2-06, §1.4-05
        self.assertEqual(([line for line in recovery_input.splitlines() if line.startswith("cur ")],
                          "the new mail" in recovery_input, "the new mail" in new_input,
                          committed, entries(self.inbox / "done"), result.stdout),
                         (["cur first", "cur second"], False, True,
                          [["first-cur", "second-cur"], ["new-id"]], ["a-cur", "b-new", "z-cur"], ANSWER.encode() * 3))

    # RFC §4.3-30 — 显式 ID 与文件名回退保持独立，发送者及关联字段只从头部读取。
    # RFC §4.3-42 — 同批分别消费显式 Message-Id 和缺省 ID，核对提交到 WAL 的两个标识及顺序。
    # RFC §4.3-31 — 极值退出状态为合法 i32；正文中的同名头保持逐字不变。
    def test_received_envelope_fields_reach_the_corresponding_provider_segments(self):
        self.configure_receiver()
        first = "第一段\n\nAnix-From: 正文\nAnix-Exit-Code: 75"
        second = "第二段\n\nAnix-In-Reply-To: 正文"
        publish(self.inbox, "z-last", {"Anix-From": "甲方", "Anix-Exit-Code": "2147483647"}, second.encode())
        publish(self.inbox, "A-first", {"Anix-Message-Id": "peer-42", "Anix-From": "乙方",
                                       "Anix-In-Reply-To": "original", "Anix-Exit-Code": "-2147483648"}, first.encode())
        self.receive()
        call, = records(self.calls)
        user, = [row["text"] for row in call["request"] if row.get("role") == "user"]
        first_part, last_part = ElementTree.fromstring("<batch>" + user + "</batch>")
        node, = [row for row in records(self.wal) if row.get("role") == "user"]
        # RFC-ASSERT §4.3-30, §4.3-42
        self.assertEqual(([part.attrib["source"] for part in (first_part, last_part)],
                          [part.attrib["from"] for part in (first_part, last_part)],
                          [part.attrib.get("in_reply_to") for part in (first_part, last_part)],
                          node["message_ids"], node["text"]),
                         (["A-first", "z-last"], ["乙方", "甲方"], ["original", None], ["peer-42", "z-last"], user))
        # RFC-ASSERT §4.3-31
        self.assertEqual([(part.attrib["exit_code"], part.text) for part in (first_part, last_part)],
                         [("-2147483648", f"\n{first}\n"), ("2147483647", f"\n{second}\n")])

    # RFC §4.3-70 — cur 恢复与 new 收件采用相同的首行规则。空行、缺冒号、带空格的前缀都是纯文本。
    # RFC §4.3-71 — 信封头省略 ID 时也使用文件名，正文里的头形行不能覆盖回退 ID。
    # RFC §4.3-72 — 两批信件进入 done 后，独立读取每封原始头部及正文，核对归档未改写字节。
    def test_plain_and_framed_mail_preserve_bodies_in_both_queue_paths(self):
        self.configure_receiver()
        messages = (
            ("A", b"", b"\nAnix-Message-Id: inside-first\r\n\n  keep-indent\n"),
            ("b", b"", b"Anix-Message-Id\n\nAnix-From: inside-second\n"),
            ("c", b"", "Anix message: 普通正文\r\n\nAnix-Message-Id: inside-third".encode()),
            ("d", b"Anix-From: real peer\n\n", b"\nAnix-From: inside-fourth\r\n\n tail"),
        )
        for queue in ("cur", "new"):
            for suffix, framing, body in reversed(messages):
                name = f"{queue}-{suffix}"
                publish_raw(self.inbox, name, framing + body)
                if queue == "cur":
                    (self.inbox / "new" / name).rename(self.inbox / "cur" / name)
        self.receive()
        calls = records(self.calls)
        users = [node for node in records(self.wal) if node.get("role") == "user"]
        self.assertEqual((len(calls), len(users)), (2, 2))
        for queue, call, stored in zip(("cur", "new"), calls, users):
            with self.subTest(queue=queue):
                seen = [row["text"] for row in call["request"] if row.get("role") == "user"][-1]
                sources = [f"{queue}-{suffix}" for suffix, _, _ in messages]
                expected = []
                for source, (_, framing, body) in zip(sources, messages):
                    sender = ' from="real peer"' if framing else ""
                    expected.append(f'<input source="{source}"{sender}>\n{body.decode()}\n</input>')
                expected_text = "\n\n".join(expected)
                # RFC-ASSERT §4.3-70, §4.3-71
                self.assertEqual((seen, stored["text"], stored["message_ids"]), (expected_text, expected_text, sources))
                archived = [(self.inbox / "done" / name).read_bytes() for name in sources]
                # RFC-ASSERT §4.3-72
                self.assertEqual(archived, [framing + body for _, framing, body in messages])

    # RFC §4.3-32 — 两封独立投递仅形成一条按文件名排序的用户消息，保留有图与无图信件的独立 ID。
    # RFC §8.1-07 — 参考实现支持同一封信中的重复媒体头；Canonical IR 和 WAL 仅保留 MIME 与路径。
    def test_maildir_media_references_survive_the_batched_canonical_ir(self):
        self.configure_receiver()
        images = [self.root / "图片 一.png", self.root / "picture-two.png"]
        for i, path in enumerate(images):
            path.write_bytes(solid_png(3, 2, (20 + i, 120, 80)))
        media_headers = "".join(f"Anix-Media: image/png {path}\n" for path in images)
        publish(self.inbox, "z-last", {"Anix-Message-Id": "plain-id"}, b"text peer")
        raw = (f"Anix-Message-Id: images-id\n{media_headers}\nimage peer").encode()
        publish_raw(self.inbox, "A-first", raw)
        self.receive()
        only_call, = records(self.calls)
        user, = [row for row in only_call["request"] if row.get("role") == "user"]
        stored, = [row for row in records(self.wal) if row.get("role") == "user"]
        # RFC-ASSERT §4.3-32
        self.assertEqual((stored["message_ids"], user["text"].index("image peer") < user["text"].index("text peer"),
                          stored["text"], entries(self.inbox / "done")),
                         (["images-id", "plain-id"], True, user["text"], ["A-first", "z-last"]))
        expected = [{"mime": "image/png", "path": str(path)} for path in images]
        # RFC-ASSERT §8.1-07
        self.assertEqual((user["media"], stored["media"]), (expected, expected))

    # RFC §4.3-09 — 在 Mock Provider 读完请求、尚未响应时直接观察 WAL、cur、done 和回复目录。
    def test_claimed_message_stays_in_cur_until_inference_commits(self):
        self.configure_receiver()
        peer = make_maildir(self.root / "peer-one")
        publish(self.inbox, "claimed", {"Anix-Message-Id": "in-flight", "Anix-Reply-To": peer}, b"work")
        self.receive()
        call, = records(self.calls)
        users = [r for r in call["wal"] if r.get("role") == "user"]
        # RFC-ASSERT §4.3-09
        self.assertEqual((users[-1]["message_ids"], call["queues"], call["replies"]),
                         (["in-flight"], {"new": [], "cur": ["claimed"], "done": []}, []))

    # RFC §4.3-10 — 在真实 WAL 上从同一祖先分两支；兄弟分支出现过的 ID 要执行，本分支重启时同 ID 要跳过。
    # RFC §4.3-11 — cur 中另两份未提交的信件按 ASCII 顺序恢复，且一次推理就全部完成。
    def test_recovery_deduplicates_only_ids_on_the_selected_branch(self):
        self.configure_receiver()
        self.receive(initial=["root"])
        leaf = records(self.wal)[-1]["id"]
        publish(self.inbox, "sibling", {"Anix-Message-Id": "shared"}, b"sibling-only")
        self.receive()

        stage_recovery(self.inbox, "other-branch", "shared", b"branch-recovery")
        self.receive("--leaf", str(leaf))
        branch_calls = records(self.calls)
        branch_text = "\n".join(r["text"] for r in branch_calls[-1]["request"] if r.get("role") == "user")
        # RFC-ASSERT §4.3-10
        self.assertEqual((len(branch_calls), "branch-recovery" in branch_text, "sibling-only" in branch_text),
                         (3, True, False))
        stage_recovery(self.inbox, "A-duplicate", "shared", b"must-skip")
        stage_recovery(self.inbox, "c-fresh", "id-c", b"later-fresh")
        stage_recovery(self.inbox, "B-fresh", "id-b", b"earlier-fresh")
        self.receive()
        calls = records(self.calls)
        user = [r["text"] for r in calls[-1]["request"] if r.get("role") == "user"][-1]
        # RFC-ASSERT §4.3-10
        self.assertEqual(("must-skip" in user, "A-duplicate" in entries(self.inbox / "done")),
                         (False, True))
        # RFC-ASSERT §4.3-11
        self.assertEqual((len(calls) - len(branch_calls), user.index("earlier-fresh") < user.index("later-fresh"),
                          entries(self.inbox / "cur"), entries(self.inbox / "done")),
                         (1, True, [], ["A-duplicate", "B-fresh", "c-fresh", "other-branch", "sibling"]))

    # RFC §3.1-12 — 用 -c "" 恢复时，旧 WAL 即使存在也不参与推理，整个文件的字节保持原样。
    # RFC §4.3-73 — 让同一对消息分别在无状态和持久模式恢复。done 里已有副本，只有活动 WAL 中的已提交 ID 可跳过。
    def test_cur_recovery_uses_only_the_active_wal_even_with_an_archived_copy(self):
        self.configure_receiver()
        publish(self.inbox, "seed", {"Anix-Message-Id": "old-id"}, b"previously committed")
        self.receive()
        original = (self.inbox / "done" / "seed").read_bytes()
        before = self.wal.read_bytes()
        self.assertEqual([r["message_ids"] for r in records(self.wal) if r.get("message_ids")], [["old-id"]])

        for suffix, context in (("memory", ""), ("persistent", self.wal)):
            with self.subTest(mode=suffix):
                copy = "A-" + suffix
                fresh = "z-" + suffix
                (self.inbox / "cur" / copy).write_bytes(original)
                stage_recovery(self.inbox, fresh, "new-id", b"uncommitted work")
                fresh_bytes = (self.inbox / "cur" / fresh).read_bytes()
                call_count = len(records(self.calls))
                self.assertEqual(self.receive(context=context), ANSWER.encode())
                call, = records(self.calls)[call_count:]
                users = [r["text"] for r in call["request"] if r.get("role") == "user"]
                # RFC-ASSERT §4.3-73
                self.assertEqual((entries(self.inbox / "cur"), (self.inbox / "done" / copy).read_bytes(),
                                  (self.inbox / "done" / fresh).read_bytes()), ([], original, fresh_bytes))
                if context == "":
                    batch, = users
                    bodies = [line for line in batch.splitlines() if line in ("previously committed", "uncommitted work")]
                    # RFC-ASSERT §3.1-12, §4.3-73
                    self.assertEqual((self.wal.read_bytes() == before, bodies),
                                     (True, ["previously committed", "uncommitted work"]))
                else:
                    committed = [r["message_ids"] for r in records(self.wal) if r.get("message_ids")]
                    # RFC-ASSERT §4.3-73
                    self.assertEqual(([text.count("previously committed") for text in users],
                                      users[-1].count("uncommitted work"), committed), ([1, 0], 1, [["old-id"], ["new-id"]]))

    # RFC §4.3-38 — 跨 WAL 分叉只继承被选父叶上的已提交 ID。父文件兄弟分支的 ID 不应使新工作被跳过。
    # RFC §5.2-31 — 持续写子 WAL 时，真实父 WAL 的字节及固定叶引用保持不变。
    def test_child_maildir_recovery_deduplicates_only_the_selected_parent_lineage(self):
        self.configure_receiver()
        publish(self.inbox, "initial", {"Anix-Message-Id": "inherited-id"}, b"selected origin")
        self.receive()
        selected = records(self.wal)[-1]["id"]
        publish(self.inbox, "sibling", {"Anix-Message-Id": "sibling-id"}, b"excluded parent sibling")
        self.receive()
        parent = self.wal.rename(self.root / "parent.wal")
        prefix = parent.read_bytes()
        fork = self.command("fork", parent, "--leaf", str(selected), "-o", self.wal)
        self.assertEqual(fork.returncode, 0, fork.stderr)
        stage_recovery(self.inbox, "a-inherited", "inherited-id", b"skip already committed")
        stage_recovery(self.inbox, "b-reuse", "sibling-id", b"recovered on child")
        self.receive()
        calls = records(self.calls)
        users = [row["text"] for row in calls[-1]["request"] if row.get("role") == "user"]
        persisted = [row["message_ids"] for row in records(self.wal) if row.get("message_ids")]
        # RFC-ASSERT §4.3-38
        self.assertEqual((len(calls), persisted, "selected origin" in users[0], "recovered on child" in users[-1],
                          any("skip already committed" in text or "excluded parent sibling" in text for text in users),
                          entries(self.inbox / "cur"), entries(self.inbox / "done")),
                         (3, [["sibling-id"]], True, True, False, [], ["a-inherited", "b-reuse", "initial", "sibling"]))
        base = records(self.wal)[0]
        # RFC-ASSERT §5.2-31
        self.assertEqual((base["type"], base["base"], parent.read_bytes()), ("branch_base", f"{parent}#{selected}", prefix))

    # RFC §4.3-40 — 已完整提交的信件即使位于 checkpoint 前，仍在活动父链内，cur 恢复不能重复推理。
    # RFC §5.2-32 — 先沿真实节点的 parent_id 证明旧消息仍是祖先，再核对恢复不追加重复 WAL 事件。
    def test_cur_recovery_does_not_repeat_a_committed_ancestor_before_a_checkpoint(self):
        self.configure_receiver()
        message_id = "committed-before-checkpoint"
        publish(self.inbox, "original", {"Anix-Message-Id": message_id}, b"one committed input")
        self.receive()
        original = self.inbox / "done" / "original"
        self.assertTrue(original.is_file())
        sent = self.command("send", self.inbox, "--control", "compact")
        self.assertEqual(sent.returncode, 0, sent.stderr)
        self.receive()
        before = records(self.wal)
        committed, = [node["id"] for node in before if node.get("message_ids") == [message_id]]
        by_id = {node["id"]: node for node in before}
        ancestors = []
        cursor = before[-1]["id"]
        while cursor is not None:
            node = by_id[cursor]
            ancestors.append(node)
            cursor = node.get("parent_id")
        # RFC-ASSERT §5.2-32
        self.assertEqual((any(node["type"] == "checkpoint" for node in ancestors),
                          committed in {node["id"] for node in ancestors}), (True, True))

        prefix = self.wal.read_bytes()
        old_calls = len(records(self.calls))
        recovered = self.inbox / "cur" / "restored-copy"
        recovered.write_bytes(original.read_bytes())
        result = self.receive()
        committed_ids = [node["id"] for node in records(self.wal) if node.get("message_ids") == [message_id]]
        # RFC-ASSERT §4.3-40, §5.2-32
        self.assertEqual((len(records(self.calls)) - old_calls, result, recovered.exists(),
                          (self.inbox / "done" / recovered.name).is_file(),
                          committed_ids, self.wal.read_bytes() == prefix),
                         (0, b"", False, True, [committed], True))

    # RFC §5.2-20 — 在第二封输入已经落盘、Provider 尚未输出时真正 SIGKILL；同一 WAL 仍可 fsck 并续写，旧字节保持不变。
    # RFC §4.3-22 — 恢复后检查已完成请求只交付一次，新信有且仅有一次匹配应答，原来的 WAL 与 inbox 均被重新使用。
    def test_killed_receiver_reopens_same_history_and_delivers_next_message(self):
        self.configure_receiver()
        peer = make_maildir(self.root / "peer-crash")

        def send(name):
            publish(self.inbox, name, {"Anix-Message-Id": name, "Anix-Reply-To": peer}, name.encode())

        send("before-kill")
        self.receive()
        self.assertEqual(len(entries(peer / "new")), 1)
        send("in-flight")
        barrier_path = self.root / "provider-barrier.sock"
        with socket.socket(socket.AF_UNIX) as barrier:
            barrier.bind(str(barrier_path))
            barrier.listen()
            barrier.settimeout(6)
            argv = [self.binary, "-q", "-c", self.wal, "--inbox", self.inbox, "case.agent"]
            with subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as receiver:
                try:
                    conn, _ = barrier.accept()
                    with conn:
                        conn.settimeout(6)
                        self.assertEqual(conn.recv(1), b"R")
                        before = records(self.wal)
                        self.assertEqual(before[-1].get("message_ids"), ["in-flight"])
                        prefix = self.wal.read_bytes()
                        receiver.kill()
                        self.assertEqual(receiver.wait(timeout=5), -signal.SIGKILL)
                finally:
                    if receiver.poll() is None:
                        receiver.kill()
                        receiver.wait(timeout=5)
        barrier_path.unlink()
        after_kill = self.command("fsck", self.wal)
        send("after-kill")
        self.receive()
        after_restart = self.command("fsck", self.wal)
        history = records(self.wal)
        # RFC-ASSERT §5.2-20
        self.assertEqual((after_kill.returncode, after_restart.returncode,
                          self.wal.read_bytes().startswith(prefix), history[-1].get("role"),
                          history[-1].get("text")), (0, 0, True, "assistant", ANSWER))
        # Only completed cycles have an unambiguous delivery guarantee. Issue
        # 69 tracks which state commits the *interrupted* request for recovery.
        replies = [envelope(p) for p in (peer / "new").iterdir()]
        completed = sorted((h["Anix-In-Reply-To"], h["Anix-Exit-Code"], body)
                           for h, body in replies if h["Anix-In-Reply-To"] in ("before-kill", "after-kill"))
        committed_ids = [i for r in history for i in r.get("message_ids", [])]
        # RFC-ASSERT §4.3-22
        self.assertEqual((completed, committed_ids.count("before-kill"), committed_ids.count("after-kill"),
                          {"before-kill", "after-kill"}.issubset(entries(self.inbox / "done"))),
                         ([(name, "0", ANSWER.encode()) for name in ("after-kill", "before-kill")], 1, 1, True))
