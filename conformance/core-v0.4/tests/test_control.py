"""Runtime §5: observe the reference aclr binary through the control path supplied by its caller."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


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
