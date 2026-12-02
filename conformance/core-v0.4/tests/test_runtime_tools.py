"""Run the reference tools with real files and their documented I/O channels."""
import json
import os
from pathlib import Path
import shlex
import shutil
import stat
import subprocess
import threading

from offline_app import OfflineApp
from tool_png import MEDIA_FIXTURES, png_shape_and_corner, solid_png, track_aview_png


PLAN = [
    {"title": "完成「甲」", "status": "done"},
    {"title": '处理中 "乙"', "status": "in_progress"},
    {"title": "待办 丙", "status": "pending"},
    {"title": "跳过 丁", "status": "skipped"},
    {"title": "失败 戊 🧪", "status": "failed"},
]
CHECKBOXES = ("x", "~", " ", "-", "!")
FLAGS = ("-d", "-i", "-p", "-s", "-f")


def markdown(steps):
    return "".join(f"- [{symbol}] {item['title']}\n" for symbol, item in zip(CHECKBOXES, steps)).encode()


class RuntimeTools(OfflineApp):
    def binary_for(self, name):
        return Path(os.environ["ANIX_RFC_BUILD_DIR"]) / name

    # RFC §1.3-03 — 私有 aedit 独立运行，使用文件和标准流即可完成编辑。
    # RFC §R5-12 — 比较 dry-run 与实写的 unified diff，检查 BOM、CRLF、权限和歧义替换失败后的原文。
    def test_aedit_preview_matches_the_applied_edit_and_preserves_file_format(self):
        target = self.root / "notes.txt"
        original = b"\xef\xbb\xbfalpha\r\nbeta\r\n"
        target.write_bytes(original)
        target.chmod(0o640)
        edited = original.replace(b"alpha", b"beta")

        def replace(old, new, *flags):
            argv = [self.binary_for("aedit"), "replace", target.name, "--old", old, "--new", new, *flags]
            return subprocess.run(argv, env=self.env, cwd=self.root, stdin=subprocess.DEVNULL,
                                  capture_output=True, timeout=5)

        preview = replace("alpha", "beta", "--dry-run")
        # RFC-ASSERT §R5-12
        self.assertEqual((preview.returncode, target.read_bytes(), b"@@ " in preview.stdout,
                          b"-alpha" in preview.stdout, b"+beta" in preview.stdout),
                         (0, original, True, True, True), preview.stderr)
        applied = replace("alpha", "beta")
        # RFC-ASSERT §1.3-03, §R5-12
        self.assertEqual((applied.returncode, applied.stdout, target.read_bytes(), stat.S_IMODE(target.stat().st_mode)),
                         (0, preview.stdout, edited, 0o640), applied.stderr)
        ambiguous = replace("beta", "ambiguous")
        # RFC-ASSERT §R5-12
        self.assertNotEqual(ambiguous.returncode, 0)
        self.assertEqual(target.read_bytes(), edited)

    def tool(self, name, *args, data=b"", search=None):
        read_fd, write_fd = os.pipe()
        with os.fdopen(read_fd, "rb") as reader, os.fdopen(write_fd, "wb") as writer:
            env = {**self.env, "ANIX_CTL": f"/dev/fd/{write_fd}"}
            if search is not None:
                env["PATH"] = search
            received = []
            # Each page reopens ANIX_CTL. A regular file would overwrite the
            # previous frame, unlike the anonymous pipe supplied by Core.
            worker = threading.Thread(target=lambda: received.append(reader.read()))
            worker.start()
            try:
                result = subprocess.run([self.binary_for(name), *args], input=data, cwd=self.root, env=env,
                                        capture_output=True, pass_fds=(write_fd,), timeout=12)
            finally:
                writer.close()
                worker.join()
        return result, received[0]

    def image_frame(self, row):
        path = track_aview_png(self, row["path"])
        metadata = (row["op"], row["mime"], stat.S_IMODE(path.stat().st_mode))
        return metadata, png_shape_and_corner(path.read_bytes())

    # RFC §6.2-01 — 本地路径与 stdin 都只向调用方提供的一条控制 JSONL 写入一份 UTF-8 附件。
    # RFC §R5-01 — 测试默认 1568 上限、显式上限、纵横比及小图不放大，输出 PNG 和权限可独立读取。
    def test_aview_image_inputs_preserve_orientation_and_bound_dimensions(self):
        path = self.root / "原始 图片.png"
        for dims, args, scripted_stdin, expected in [
            ((1600, 800), [path], False, (1568, 784)),
            ((8, 16), ["--max-dim", "8", "-"], True, (4, 8)),
            ((3, 5), ["--max-dim", "12", path], False, (3, 5)),
        ]:
            with self.subTest(dims=dims, from_stdin=scripted_stdin):
                color = (20, 140, 208)
                raw = solid_png(*dims, color)
                path.write_bytes(raw)
                result, wire = self.tool("aview", *args, data=raw if scripted_stdin else b"")
                self.assertEqual(result.returncode, 0, result.stderr)
                row = json.loads(wire)
                # RFC-ASSERT §6.2-01
                self.assertEqual((wire.count(b"\n"), wire.endswith(b"\n"), row.get("source")),
                                 (1, True, "stdin" if scripted_stdin else path.name))
                shape = self.image_frame(row)
                # RFC-ASSERT §R5-01
                self.assertEqual(shape, (("media", "image/png", 0o600), (expected, color)))

    # RFC §6.2-01 — 请求 PDF 页时，控制流中的每个附件都拥有自己的一条 JSONL 记录。
    # RFC §R5-02 — 通过真实系统渲染器核对默认页及合法页区间的几何和颜色，兼测路径与 stdin。
    def test_aview_renders_selected_pdf_pages_into_distinct_private_images(self):
        renderer = next((path for name in ("pdftoppm", "mutool", "gs") if (path := shutil.which(name))), None)
        self.assertIsNotNone(renderer, "PDF rendering requires pdftoppm, mutool or gs")
        search = f"{Path(renderer).parent}:{self.env['PATH']}"
        pdf = MEDIA_FIXTURES / "four-pages.pdf"
        cases = [
            ([pdf], b"", [(1, (48, 48), (255, 0, 0))]),
            (["--pages", "2-4", "-"], pdf.read_bytes(),
             [(2, (48, 24), (0, 255, 0)), (3, (48, 16), (255, 0, 255)), (4, (24, 48), (0, 0, 255))]),
        ]
        for args, data, expected in cases:
            with self.subTest(args=args):
                result, wire = self.tool("aview", "--max-dim", "48", *args, data=data, search=search)
                self.assertEqual(result.returncode, 0, result.stderr)
                frames = [json.loads(line) for line in wire.splitlines()]
                # RFC-ASSERT §6.2-01
                self.assertEqual((wire.count(b"\n"), [row["op"] for row in frames]),
                                 (len(expected), ["media"] * len(expected)))
                observations = []
                for row in frames:
                    metadata, (dims, rgb) = self.image_frame(row)
                    page = int(row["source"].rsplit("#page=", 1)[-1])
                    observations.append((page, dims, tuple(255 if c >= 243 else 0 if c <= 12 else c for c in rgb), metadata))
                # RFC-ASSERT §R5-02
                self.assertEqual(sorted(observations),
                                 [(page, dims, rgb, ("media", "image/png", 0o600)) for page, dims, rgb in expected])

    # RFC §6.2-01 — 无效输入不会在指定的 ANIX_CTL 输出半帧或假附件。
    # RFC §R5-03 — 空输入、损坏的图片、无效尺寸及倒序 PDF 页区间分别失败，并报告可观察诊断。
    def test_aview_rejects_invalid_input_without_publishing_a_media_frame(self):
        pdf = MEDIA_FIXTURES / "four-pages.pdf"
        for options, data in [(("-",), b""), (("-",), b"not an image"),
                              (("--max-dim", "0", "-"), solid_png(5, 2, (0, 0, 255))),
                              (("--pages", "3-2", str(pdf)), b"")]:
            with self.subTest(options=options, data_size=len(data)):
                result, wire = self.tool("aview", *options, data=data)
                # RFC-ASSERT §6.2-01, §R5-03
                self.assertEqual((result.returncode != 0, bool(result.stderr), wire), (True, True, b""))

    # RFC §6.2-01 — 每次调用的控制通道是单行 UTF-8 JSONL，标题中的引号与 Unicode 往返。
    # RFC §R5-04 — Markdown 五态、对应短选项及 clear 生成同形计划快照。
    def test_aplan_markdown_flags_and_clear_publish_exact_steps(self):
        options = [value for arg, step in zip(FLAGS, PLAN) for value in (arg, step["title"])]
        for args, body, steps in [([], markdown(PLAN), PLAN), (options, b"", PLAN), (["clear"], b"", [])]:
            with self.subTest(args=args):
                result, wire = self.tool("aplan", *args, data=body)
                # RFC-ASSERT §6.2-01
                self.assertEqual((wire.count(b"\n"), wire.endswith(b"\n")), (1, True))
                # RFC-ASSERT §R5-04
                self.assertEqual((result.returncode, json.loads(wire)), (0, {"op": "plan", "steps": steps}), result.stderr)

    # RFC §6.2-09 — 巨量多字节清单只产出一条满足帧限的合法 UTF-8 记录。
    # RFC §R5-05 — 超长输入仍给出本次步骤快照，保留开头条目的顺序和有效 Unicode。
    def test_aplan_bounds_a_large_unicode_checklist_to_one_control_frame(self):
        large_checklist = "".join(f"- [ ] {i}: " + "🦀" * 250 + "\n" for i in range(420)).encode()
        result, wire = self.tool("aplan", data=large_checklist)
        decoded = json.loads(wire.decode("utf-8"))
        # RFC-ASSERT §6.2-09
        self.assertEqual((result.returncode, wire.count(b"\n"), wire.endswith(b"\n"), len(wire) < 64000),
                         (0, 1, True, True), result.stderr)
        # RFC-ASSERT §R5-05
        self.assertEqual((decoded["op"], [row["title"].split(":")[0] for row in decoded["steps"][:3]],
                          {row["status"] for row in decoded["steps"]}),
                         ("plan", ["0", "1", "2"], {"pending"}))

    # RFC §8.4-16 — 实际计划快照和清空按同一工具调用的 Trace 事件次序发出，公共信封完整。
    # RFC §R5-06 — 私有步骤文本只进 Trace，WAL 与初始冻结提示保持原样，重启也不回放计划。
    def test_live_plan_updates_are_ephemeral_across_tool_execution_and_wal_resume(self):
        self.script({"shell": "/bin/sh"}, prompt="frozen plan test")
        title = '仅出现在计划里的 "🧭"'
        plan = self.root / "checklist"
        plan.write_text(f"- [~] {title}\n")
        tool = shlex.quote(str(self.binary_for("aplan")))
        cmd = f"{tool} < checklist >/dev/null && {tool} clear >/dev/null"
        frame = {"type": "tool_call", "name": "shell", "id": "run-plan", "arguments": {"cmd": cmd}}
        config = self.root / "responses.json"
        config.write_text(json.dumps([[frame, {"type": "done", "finish_reason": "tool_calls"}],
                                      [{"type": "text_delta", "text": "plan done"}, {"type": "done", "finish_reason": "stop"}]]))
        first = self.success("-q", "-c", self.wal)
        observations = self.records(self.calls)
        report = self.records(self.trace)
        before = self.wal.read_bytes()
        keys = {"v", "ts", "pid", "ppid", "agent", "type"}
        updates = [row for row in report if row["type"] == "plan_update"]
        kinds = [row["type"] for row in report if row["type"] in ("tool_start", "tool_end", "plan_update")]
        # RFC-ASSERT §8.4-16
        self.assertEqual((kinds, [row["steps"] for row in updates], all(keys <= row.keys() for row in updates)),
                         (["tool_start", "plan_update", "plan_update", "tool_end"],
                          [[{"title": title, "status": "in_progress"}], []], True))
        config.unlink()
        second = self.success("-q", "-c", self.wal, args=("after resume",))
        resumed = self.records(self.calls)
        frozen = [[row["text"] for row in call["ir"] if row.get("role") == "system"]
                  for call in observations + resumed]
        history = self.records(self.wal)
        needle = json.dumps(title, ensure_ascii=False)[1:-1]
        # RFC-ASSERT §R5-06
        self.assertEqual((first.stdout, second.stdout, needle in json.dumps(history, ensure_ascii=False),
                          needle in json.dumps(observations + resumed, ensure_ascii=False),
                          len(set(tuple(items) for items in frozen)), bool(frozen[0]),
                          self.wal.read_bytes().startswith(before),
                          [row for row in self.records(self.trace) if row["type"] == "plan_update"]),
                         (b"plan done", b"answer", False, False, 1, True, True, []))
