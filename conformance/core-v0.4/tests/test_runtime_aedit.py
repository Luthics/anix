"""Check the installed editor's shell contract, patch transactions and unified diff output."""
import json
import os
from pathlib import Path
import stat
import subprocess

from offline_app import OfflineApp


class RuntimeAedit(OfflineApp):
    def edit(self, *args, data):
        binary = Path(os.environ["ANIX_RFC_BUILD_DIR"]) / "aedit"
        return subprocess.run([binary, *args], cwd=self.root, env=self.env, input=data,
                              capture_output=True, timeout=6)

    # RFC §2-01 — 用户 PATH 同名工具作为对照；Core 启动的 Shell 应命中私有 aedit，第二轮 IR 可见真实 diff。
    # RFC §R5-13 — write 的 dry-run 不能创建文件，实写保留 UTF-8 正文；create-only 遇到已有文件必须拒绝覆盖。
    def test_shell_discovers_private_aedit_and_reports_each_write_outcome(self):
        tools = self.root / ".local/libexec/anix/tools"
        tools.mkdir(parents=True)
        editor = tools / "aedit"
        editor.symlink_to(Path(os.environ["ANIX_RFC_BUILD_DIR"]) / "aedit")
        decoy = self.root / "user-bin/aedit"
        decoy.parent.mkdir()
        decoy.write_text("#!/bin/sh\ntouch ran-decoy\nexit 29\n")
        decoy.chmod(0o700)
        self.env["PATH"] = f"{decoy.parent}:{self.env['PATH']}"
        self.script({"shell": "/bin/sh"})
        original = "第一行\nsecond\n".encode()
        (self.root / "draft").write_bytes(original)
        (self.root / "alternative").write_bytes(b"wrong content\n")
        commands = [
            "command -v aedit && aedit write notes.txt --dry-run <draft && test ! -e notes.txt",
            "aedit write notes.txt --create-only <draft",
            "aedit write notes.txt --create-only <alternative",
        ]
        replies = [[{"type": "tool_call", "name": "shell", "id": f"write-{i}", "arguments": {"cmd": cmd}},
                    {"type": "done", "finish_reason": "tool_calls"}] for i, cmd in enumerate(commands)]
        replies.append([{"type": "text_delta", "text": "finished"}, {"type": "done", "finish_reason": "stop"}])
        (self.root / "responses.json").write_text(json.dumps(replies))
        result = self.success("-q")
        tools_ir = [r for r in self.records(self.calls)[-1]["ir"] if r.get("role") == "tool"]
        # RFC-ASSERT §2-01
        self.assertEqual(([r["tool_call_id"] for r in tools_ir], str(editor) in tools_ir[0]["text"],
                          (self.root / "ran-decoy").exists(), result.stdout),
                         (["write-0", "write-1", "write-2"], True, False, b"finished"))
        preview, applied, refused = [r["text"].split("\n", 1) for r in tools_ir]
        # RFC-ASSERT §R5-13
        self.assertEqual((preview[0].endswith("exit=0"), applied[0].endswith("exit=0"),
                          refused[0].endswith("exit=0"), "+第一行" in preview[1],
                          preview[1].split("\n", 1)[1], (self.root / "notes.txt").read_bytes()),
                         (True, True, False, True, applied[1], original))

    # RFC §1.3-03 — 独立发行工具从 stdin 接收两种补丁格式，不依赖 Core 或 WAL。
    # RFC §R5-14 — 同一补丁第二个文件匹配失败时保留两个原文件；修正后预览与实写一致，保留 BOM、CRLF 与权限。
    def test_patch_validates_every_file_before_applying_either_patch_format(self):
        first, second = self.root / "first.txt", self.root / "second.txt"
        originals = (b"\xef\xbb\xbfalpha\r\n", b"beta\n")
        patches = {
            "begin": b"*** Begin Patch\n*** Update File: first.txt\n@@\n-alpha\n+one\n"
                     b"*** Update File: second.txt\n@@\n-beta\n+two\n*** End Patch\n",
            "unified": b"--- a/first.txt\n+++ b/first.txt\n@@ -1 +1 @@\n-alpha\n+one\n"
                       b"--- a/second.txt\n+++ b/second.txt\n@@ -1 +1 @@\n-beta\n+two\n",
        }
        for kind, patch in patches.items():
            with self.subTest(kind=kind):
                first.write_bytes(originals[0])
                second.write_bytes(originals[1])
                first.chmod(0o640)
                refused = self.edit("patch", data=patch.replace(b"-beta", b"-absent"))
                # RFC-ASSERT §R5-14
                self.assertEqual((refused.returncode != 0, first.read_bytes(), second.read_bytes()),
                                 (True, *originals), refused.stderr)
                preview = self.edit("patch", "--dry-run", data=patch)
                # RFC-ASSERT §R5-14
                self.assertEqual((preview.returncode, first.read_bytes(), second.read_bytes()),
                                 (0, *originals), preview.stderr)
                applied = self.edit("patch", data=patch)
                # RFC-ASSERT §1.3-03, §R5-14
                self.assertEqual((applied.returncode, applied.stdout, first.read_bytes(), second.read_bytes(),
                                  stat.S_IMODE(first.stat().st_mode)),
                                 (0, preview.stdout, b"\xef\xbb\xbfone\r\n", b"two\n", 0o640), applied.stderr)

    # RFC §1.3-03 — 独立进程报告补丁落盘失败，直接读取文件系统观察实际结果。
    # RFC §R5-14 — 第一项能写、第二项目标的父路径已是普通文件；整体失败应保留两个输入的原始字节。
    def test_failed_patch_destination_preserves_other_files(self):
        first, occupied = self.root / "notes.txt", self.root / "occupied"
        first.write_bytes(b"original\n")
        occupied.write_bytes(b"regular file\n")
        patch = (b"*** Begin Patch\n*** Update File: notes.txt\n@@\n-original\n+modified\n"
                 b"*** Add File: occupied/new.txt\n+new\n*** End Patch\n")
        result = self.edit("patch", data=patch)
        # RFC-ASSERT §1.3-03
        self.assertNotEqual(result.returncode, 0, result.stdout)
        # RFC-ASSERT §R5-14
        self.assertEqual((first.read_bytes(), occupied.read_bytes()), (b"original\n", b"regular file\n"), result.stderr)

    def replay_write_diff(self, before, after):
        source = self.root / "notes.txt"
        source.write_bytes(before)
        other = self.root / "independent"
        other.mkdir(exist_ok=True)
        replica = other / source.name
        replica.write_bytes(before)
        preview = self.edit("write", source.name, "--dry-run", data=after)
        self.assertEqual((preview.returncode, source.read_bytes()), (0, before), preview.stderr)
        applied = self.edit("write", source.name, data=after)
        self.assertEqual((applied.returncode, applied.stdout, source.read_bytes()), (0, preview.stdout, after),
                         applied.stderr)
        replay = subprocess.run(["git", "apply", "--whitespace=nowarn", "-"], cwd=other, env=self.env,
                                input=preview.stdout, capture_output=True, timeout=6)
        return replay, replica.read_bytes()

    # RFC §1.3-03 — 只用独立 aedit 的 stdout 驱动另一个标准补丁消费者。
    # RFC §R5-15 — 同时核对正文与最后一个 LF，覆盖加、删 LF 以及新内容本来就没有 LF 的情形。
    def test_unified_diff_replays_the_final_newline_exactly(self):
        for before, after in ((b"old\n", b"new\n"), (b"same", b"same\n"), (b"same\n", b"same"),
                              (b"old\n", b"new"), (b"old", b"new")):
            with self.subTest(before=before, after=after):
                replay, content = self.replay_write_diff(before, after)
                # RFC-ASSERT §1.3-03, §R5-15
                self.assertEqual((replay.returncode, content), (0, after), replay.stderr)

    # RFC §1.3-03 — 对照独立 aedit 实际写出的文件和 git apply 仅凭其 diff 生成的副本。
    # RFC §R5-15 — 文本变长时，若 stdout 仍声明为标准 unified diff，每个 hunk 必须能完整重放。
    def test_unified_diff_remains_applicable_for_long_edits(self):
        for lines in (58, 59, 100):
            with self.subTest(lines=lines):
                after = b"new\n" * lines
                replay, content = self.replay_write_diff(b"old\n" * lines, after)
                # RFC-ASSERT §1.3-03, §R5-15
                self.assertEqual((replay.returncode, content == after), (0, True), replay.stderr)
