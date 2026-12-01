"""Witness actual aview output across the Core tool/WAL boundary and real adapter HTTP."""
import json
import os
from pathlib import Path
import shlex
import stat

from reference_http import ReferenceHTTPApp, completion, sse
from test_reference_dialects import CALL_ID, anthropic_frames, chat_frames, responses_frames
from tool_png import png_shape_and_corner, solid_png, track_aview_png
from http_fixture import pictures


class ReferenceMedia(ReferenceHTTPApp):
    def queue_attachment_tool(self, dialect):
        aview = Path(os.environ["ANIX_RFC_BUILD_DIR"]) / "aview"
        source = self.root / "输入 图片.png"
        source.write_bytes(solid_png(12, 6, (32, 192, 185)))
        rejected = self.root / "nonmedia.jsonl"
        rejected.write_text(json.dumps({"op": "media", "mime": "text/plain", "path": str(source)}) + "\n")
        command = shlex.join([str(aview), "--max-dim", "6", str(source)]) + ' && cat nonmedia.jsonl > "$ANIX_CTL"'
        args = [json.dumps({"cmd": command}, ensure_ascii=False)]
        frames = {"openai-responses": responses_frames, "openai-compat": chat_frames, "anthropic": anthropic_frames}
        terminal = b"" if dialect == "anthropic" else completion(dialect)
        self.http.replies.append((200, sse(*frames[dialect](args)) + terminal))

    def saved_tool_image(self):
        row, = [row for row in self.records(self.wal) if row.get("role") == "tool"]
        item, = row["media"]
        image = track_aview_png(self, item["path"])
        return row, item, image

    # RFC §6.2-10 — 真实 aview PNG 和不在白名单的 MIME 同批写 ANIX_CTL；只保留有效附件。
    # RFC §8.1-05 — 三种真实适配器发送 PNG 原始字节，WAL 仅记录 mime/path 并且工具 ID 保持闭合。
    # RFC §R5-07 — 实际 aview 缩小图片并生成私有 PNG，从真实 Provider 请求核对同一份文件。
    # RFC §6.2-12 — 实际媒体附件控制帧进入工具 IR，只有许可 MIME 会随结果保存与转发。
    def test_real_aview_output_reaches_all_three_adapters_and_mime_filter(self):
        for dialect in ("openai-responses", "openai-compat", "anthropic"):
            with self.subTest(dialect=dialect):
                self.wal.unlink(missing_ok=True)
                self.configure_adapter(dialect, shell="/bin/sh")
                before = len(self.http.requests)
                self.queue_attachment_tool(dialect)
                self.queue_text(dialect, "saw image")
                result = self.success("-q", "-c", self.wal)
                row, _, image = self.saved_tool_image()
                wire = self.http.requests[before:]
                bytes_ = image.read_bytes()
                # RFC-ASSERT §6.2-10, §6.2-12
                self.assertEqual((row["media"], row["tool_call_id"]), ([{"mime": "image/png", "path": str(image)}], CALL_ID))
                # RFC-ASSERT §8.1-05
                self.assertEqual((len(wire), list(pictures(wire[0])), list(pictures(wire[-1])),
                                  "base64," in self.wal.read_text(), result.stdout),
                                 (2, [], [("image/png", bytes_)], False, b"saw image"))
                # RFC-ASSERT §R5-07
                self.assertEqual((stat.S_IMODE(image.stat().st_mode), png_shape_and_corner(bytes_)),
                                 (0o600, ((6, 3), (32, 192, 185))))

    # RFC §8.1-06 — 同一个 WAL 和附件路径在进程重启后读取变更后的 PNG 字节，原有 WAL 字节保持原样。
    def test_adapter_reads_replaced_media_from_the_persisted_path_on_resume(self):
        dialect = "openai-responses"
        self.configure_adapter(dialect, shell="/bin/sh")
        self.queue_attachment_tool(dialect)
        self.queue_text(dialect, "first")
        self.success("-q", "-c", self.wal)
        _, media, image = self.saved_tool_image()
        original = image.read_bytes()
        prefix = self.wal.read_bytes()
        replacement = solid_png(3, 6, (200, 60, 45))
        image.write_bytes(replacement)
        self.queue_text(dialect, "read replacement")
        result = self.success("-q", "-c", self.wal, args=("continue",))
        before, after = [list(pictures(req)) for req in self.http.requests[-2:]]
        # RFC-ASSERT §8.1-06
        self.assertEqual((before, after, self.wal.read_bytes().startswith(prefix), media["path"], result.stdout),
                         ([("image/png", original)], [("image/png", replacement)], True, str(image), b"read replacement"))

    # RFC §8.2-12 — 参考 Responses 驱动收到 HTTP 415 后报一次不可重试的 unsupported_media。
    # RFC §8.4-17 — Trace 中和真实二次请求关联的错误只出现一次，成功交付为空。
    def test_reference_http_rejection_of_a_real_image_is_never_retried(self):
        dialect = "openai-responses"
        self.configure_adapter(dialect, shell="/bin/sh")
        self.queue_attachment_tool(dialect)
        self.http.replies.append((415, b'{"error":{"message":"image input is not supported"}}'))
        result = self.invoke("-q", "-c", self.wal)
        _, _, image = self.saved_tool_image()
        events = self.records(self.trace)
        errors = [(e.get("code"), e.get("retryable")) for e in events if e["type"] == "provider_error"]
        second = self.http.requests[1]
        # RFC-ASSERT §8.2-12
        self.assertEqual((result.returncode, len(self.http.requests), list(pictures(second))),
                         (1, 2, [("image/png", image.read_bytes())]), result.stderr)
        # RFC-ASSERT §8.4-17
        self.assertEqual((errors, result.stdout), ([("unsupported_media", False)], b""))
