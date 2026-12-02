"""Exercise the reference aclr writer and Core's control pipe reader."""
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import time
import unittest

from offline_app import OfflineApp
from test_history import text_frames, tool_frames


def encode_control(frame):
    return json.dumps(frame, ensure_ascii=False, separators=(",", ":")).encode() + b"\n"


def plan_frame(title):
    return {"op": "plan", "steps": [{"title": title, "status": "pending"}]}


def pad_utf8(size):
    glyphs, remainder = divmod(size, len("🦀".encode()))
    return "🦀" * glyphs + "x" * remainder


class ControlFrames(unittest.TestCase):
    # RFC §6.2-01 — 对照 Runtime §5 的 aclr -s/-t，在自定义控制路径读取一条 JSONL，手工摘要中的换行、引号和 Unicode 均可往返。
    # RFC §6.2-02 — 对照 Runtime §5，无摘要的 -t 发出省略 summary 的 fold 帧，显式摘要按原文字节解码。
    def test_aclr_writes_one_frame_to_the_supplied_control_path(self):
        summary = '第一行\n"quoted"\t第二行'
        cases = [(["-s"], {"op": "compact"}),
                 (["-t", "3"], {"op": "fold", "from_turn": 3}),
                 (["-t", "3", summary], {"op": "fold", "from_turn": 3, "summary": summary})]
        with tempfile.TemporaryDirectory() as area:
            ctl = Path(area) / "control frames"
            for args, expected in cases:
                with self.subTest(args=args):
                    ctl.write_bytes(b"")
                    result = subprocess.run([os.environ["ANIX_RFC_ACLR"], *args], capture_output=True,
                                            stdin=subprocess.DEVNULL, timeout=5, env={"ANIX_CTL": str(ctl)})
                    self.assertEqual(result.returncode, 0, result.stderr)
                    wire = ctl.read_bytes()
                    # RFC-ASSERT §6.2-01
                    self.assertEqual((wire.count(b"\n"), wire[-1:]), (1, b"\n"))
                    # RFC-ASSERT §6.2-01, §6.2-02
                    self.assertEqual(json.loads(wire.decode("utf-8")), expected)

    # RFC §R5-16 — #41 分别省略参数、传空串、纯空白、字面文本 null 和有首尾空白的正文，记录真实 aclr 的退出码。
    # RFC §6.2-21 — 核对每次成功发布的唯一 UTF-8 JSONL 中字段是否存在以及原文；若拒绝，控制文件仍为空。
    def test_aclr_distinguishes_omitted_summary_from_explicit_cli_arguments(self):
        outcomes = []
        with tempfile.TemporaryDirectory() as area:
            ctl = Path(area) / "control"
            env = {key: os.environ[key] for key in ("SystemRoot", "PATH") if key in os.environ}
            env["ANIX_CTL"] = str(ctl)
            for label, args in (("省略", []), ("空串", [""]), ("两个空格", ["  "]), ("Unicode 空白", ["\t\u3000"]),
                                ("文本 null", ["null"]), ("有首尾空白的正文", ["  雪\n尾\t"])):
                with self.subTest(label=label):
                    ctl.write_bytes(b"")
                    run = subprocess.run([os.environ["ANIX_RFC_ACLR"], "-t", "1", *args], env=env,
                                         stdin=subprocess.DEVNULL, capture_output=True, timeout=5)
                    wire = ctl.read_bytes()
                    ambiguous = bool(args) and not args[0].strip()
                    # RFC-ASSERT §R5-16
                    self.assertIn(run.returncode, (0, 2) if ambiguous else (0,), run.stderr)
                    if run.returncode:
                        self.assertEqual((wire, run.stdout, bool(run.stderr)), (b"", b"", True))
                        outcome = f"退出 {run.returncode}，未写帧"
                    else:
                        frame = json.loads(wire.decode("utf-8"))
                        omitted = {"op": "fold", "from_turn": 1}
                        supplied = {**omitted, "summary": args[0]} if args else omitted
                        allowed = (omitted, supplied) if ambiguous else (supplied,)
                        # RFC-ASSERT §6.2-21
                        self.assertEqual((wire.count(b"\n"), wire[-1:]), (1, b"\n"))
                        # RFC-ASSERT §6.2-21
                        self.assertIn(frame, allowed)
                        outcome = "写入手工摘要" if "summary" in frame else "省略 summary"
                    outcomes.append(label + " " + outcome)
        self.issue_observations = {41: "aclr 命令行。 " + "。 ".join(outcomes)}
        print(self.issue_observations[41], flush=True)

    # RFC §5.1-14 — 参考工具拒绝没有正整数 turn ID 的 -t，turn 0 不会发出折叠请求。
    # RFC §R5-10 — 缺少 turn ID、负数、非数字和 u64 溢出均在写入控制通道前退出。
    def test_aclr_rejects_invalid_turn_syntax_before_publishing_a_frame(self):
        with tempfile.TemporaryDirectory() as area:
            ctl = Path(area) / "control"
            ctl.touch()
            for args in [("-t",), ("-t", "0"), ("-t", "-1"), ("-t", "not-a-turn"), ("-t", str(2**64))]:
                with self.subTest(args=args):
                    result = subprocess.run([os.environ["ANIX_RFC_ACLR"], *args], capture_output=True,
                                            stdin=subprocess.DEVNULL, timeout=5, env={"ANIX_CTL": str(ctl)})
                    # RFC-ASSERT §5.1-14, §R5-10
                    self.assertEqual((result.returncode, ctl.read_bytes(), result.stdout, b"turn_id" in result.stderr),
                                     (2, b"", b"", True), result.stderr)


class CoreControlPipe(OfflineApp):
    def setUp(self):
        super().setUp()
        self.script({"shell": "/bin/sh"})
        self.control_command = 'cat control-stream > "$ANIX_CTL"'
        self.configure_control_tool(self.control_command + " && printf tool-payload")

    def configure_control_tool(self, command):
        (self.root / "responses.json").write_text(json.dumps([tool_frames(command, "ctl-pipe"), text_frames("after tool")]))

    def media(self, filename):
        return {"mime": "image/png", "path": str(self.root / (filename + ".png"))}

    def run_control_stream(self, wire):
        self.wal.unlink(missing_ok=True)
        (self.root / "control-stream").write_bytes(wire)
        result = self.success("-q", "-c", self.wal, "--no-compact")
        return result, *self.control_tool_records()

    def control_tool_records(self):
        requests = self.records(self.calls)
        tool, = [row for row in requests[-1]["ir"] if row.get("role") == "tool"]
        saved, = [row for row in self.records(self.wal) if row.get("role") == "tool"]
        return tool, saved

    def watch_plans_before_releasing_tool(self, wire, last_title):
        ready, release = self.root / "tool-is-waiting", self.root / "release-tool"
        for path in (self.wal, self.calls, ready, release):
            path.unlink(missing_ok=True)
        (self.root / "control-stream").write_bytes(wire)
        live = []
        with self.trace.open("wb") as trace:
            argv = [self.binary, "-q", "-c", self.wal, "--no-compact", f"--trace-fd={trace.fileno()}",
                    self.agent, "--", "input"]
            with subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, pass_fds=(trace.fileno(),)) as proc:
                try:
                    deadline = time.monotonic() + 6
                    while time.monotonic() < deadline and proc.poll() is None:
                        if ready.exists():
                            rows = [json.loads(line) for line in self.trace.read_bytes().split(b"\n")[:-1]]
                            live = [r["steps"] for r in rows if r["type"] == "plan_update"]
                            if plan_frame(last_title)["steps"] in live:
                                break
                        time.sleep(0.02)
                finally:
                    release.touch()
                    try:
                        stdout, stderr = proc.communicate(timeout=6)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.communicate(timeout=3)
                        raise
        self.assertEqual((proc.returncode, stdout), (0, b"after tool"), stderr)
        return live

    # RFC §6.2-18 — 非 UTF-8、损坏 JSON、超长帧各后接一条有效附件，再以残缺 JSON 到达 EOF。只提交有效附件。
    # RFC §6.1-13 — 控制管道中的坏数据只能影响对应控制帧，工具的原始捕获和正常最终回复不混入这些字节。
    def test_malformed_control_lines_do_not_consume_the_following_valid_frames(self):
        def attachment(name, **extra):
            return encode_control({"op": "media", **self.media(name), **extra})

        accepted = ["first", "after-utf8", "after-json", "after-size"]
        wire = b"".join([
            attachment(accepted[0]),
            attachment("bad-encoding", source="REPLACE-THIS").replace(b"REPLACE-THIS", b"\xff"),
            attachment(accepted[1]),
            attachment("bad-json").rstrip(b"\n") + b" trailing bytes\n",
            attachment(accepted[2]),
            attachment("oversize", source="字" * 22000),
            attachment(accepted[3]),
            attachment("partial-eof")[:-2],
        ])
        result, tool, saved = self.run_control_stream(wire)
        attachments = [self.media(name) for name in accepted]
        # RFC-ASSERT §6.2-18
        self.assertEqual((tool.get("media"), saved.get("media")), (attachments, attachments))
        # RFC-ASSERT §6.1-13
        self.assertEqual((tool["tool_call_id"], tool["text"], saved["text"], result.stdout),
                         ("ctl-pipe", f'[t{tool["turn_id"]}] exit=0\ntool-payload', tool["text"], b"after tool"))

    # RFC §6.2-19 — 以含 LF 的 UTF-8 字节数覆盖两个 KB 口径的边界。等长 Plan 与 Media 的接受结果一致。
    # RFC §R5-11 — 工具被暂停时已能读取全部已接受的计划。先写的大帧不能晚于后写的小帧，计划只出现在 Trace。
    def test_plan_updates_keep_pipe_order_at_the_control_frame_size_boundary(self):
        (self.root / "wait-for-test").write_text("""from pathlib import Path
import time

Path("tool-is-waiting").touch()
deadline = time.monotonic() + 15
while not Path("release-tool").exists() and time.monotonic() < deadline:
    time.sleep(0.02)
""")
        self.configure_control_tool(self.control_command + f" && exec {shlex.quote(sys.executable)} wait-for-test")
        media = self.media("edge-image")
        media_frame = {"op": "media", **media, "source": ""}
        before, after = "plan-before", "plan-after"
        edge_prefix = "edge-ctl-plan "
        initial_plan_size = len(encode_control(plan_frame(edge_prefix)))
        initial_media_size = len(encode_control(media_frame))
        for size in (63999, 64000, 64001, 65536, 65537, 65538):
            with self.subTest(bytes_with_lf=size):
                edge = edge_prefix + pad_utf8(size - initial_plan_size)
                plan_bytes = encode_control(plan_frame(edge))
                media_bytes = encode_control({**media_frame, "source": pad_utf8(size - initial_media_size)})
                self.assertEqual((len(plan_bytes), len(media_bytes)), (size, size))
                wire = encode_control(plan_frame(before)) + plan_bytes + media_bytes + encode_control(plan_frame(after))
                live = self.watch_plans_before_releasing_tool(wire, after)
                tool, saved = self.control_tool_records()
                updates = [row["steps"] for row in self.records(self.trace) if row["type"] == "plan_update"]
                labels = [steps[0]["title"].partition(" ")[0] for steps in updates]
                # The RFC leaves the intermediate byte limits open. Use the equal-size media frame as a control.
                accepted = {63999: True, 65538: False}.get(size, bool(tool.get("media")))
                attachments = [media] if accepted else []
                edge_label = edge_prefix.rstrip()
                # RFC-ASSERT §6.2-19
                self.assertEqual((edge_label in labels, tool.get("media", []), saved.get("media", [])),
                                 (accepted, attachments, attachments))
                expected = [before, edge, after] if accepted else [before, after]
                # RFC-ASSERT §R5-11
                self.assertEqual((labels, live == updates, updates == [plan_frame(title)["steps"] for title in expected],
                                  edge_label.encode() in self.wal.read_bytes(), edge_label.encode() in self.calls.read_bytes()),
                                 ([title.partition(" ")[0] for title in expected], True, True, False, False))
