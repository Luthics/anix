"""Exercise context and turn budgets at actual Provider dispatch boundaries."""
import json

from offline_app import OfflineApp
from test_history import text_frames, tool_frames


class Budget(OfflineApp):
    def respond(self, *requests):
        (self.root / "responses.json").write_text(json.dumps(requests))

    def probe_context(self, *options, args):
        # A non-retryable reply with no usage leaves the measured context intact.
        self.respond([{"type": "error", "code": "probe", "message": "measure context", "retryable": False}])
        result = self.invoke("-q", "--no-compact", "--max-tokens", "4096", *options, args=args)
        self.assertEqual((result.returncode, len(self.records(self.calls))), (1, 1), result.stderr)
        end, = [row for row in self.records(self.trace) if row["type"] == "run_end"]
        return end["context"]["tokens"]

    # RFC §5.1-19 — 基准只计 input_tokens 和 output_tokens，缓存与推理子计数不重复计入。给同一尾部增加三个 ASCII 字节或一个三字节汉字，水位各增加 1。
    # RFC §5.1-20 — 从同一 WAL 前缀重放同一输入，硬上限分别低于、等于、高于水位 1 token。
    # RFC §5.4-02 — 只有严格超限的一组退出 124，Provider 没收到请求，WAL 没有新增助理记录。
    def test_metered_tail_counts_utf8_bytes_at_the_hard_budget_boundary(self):
        self.mask_contract_hook()
        estimates = []
        for details in ((0, 0, 0), (600, 200, 7)):
            self.wal.unlink(missing_ok=True)
            usage = dict(zip(("cached_tokens", "cache_write_tokens", "reasoning_tokens"), details, strict=True))
            usage.update(input_tokens=1090, output_tokens=10)
            self.respond(text_frames("metered prefix", usage=usage))
            self.success("-q", "-c", self.wal, "--no-compact", args=("historical user",))
            ended, = [r for r in self.records(self.trace) if r["type"] == "run_end"]
            # RFC-ASSERT §5.1-19
            self.assertEqual(ended["context"]["tokens"], 1100)
            prefix_bytes = self.wal.read_bytes()
            estimates.append((self.probe_context("-c", self.wal, args=("tail",)), prefix_bytes))
        (measured, _), (with_details, prefix) = estimates
        # RFC-ASSERT §5.1-19
        self.assertEqual(with_details, measured)

        for suffix in ("abc", "字"):
            with self.subTest(suffix=suffix):
                self.wal.write_bytes(prefix)
                extra = self.probe_context("-c", self.wal, args=("tail" + suffix,))
                # RFC-ASSERT §5.1-19
                self.assertEqual(extra, measured + 1)

        self.respond(text_frames("budget accepted"))
        for cap in (measured - 1, measured, measured + 1):
            with self.subTest(cap=cap):
                self.wal.write_bytes(prefix)
                result = self.invoke("-q", "-c", self.wal, "--no-compact", "--max-tokens", str(cap),
                                     args=("tail",))
                calls = self.records(self.calls) if self.calls.exists() else []
                added_rows = self.records(self.wal)[len(prefix.splitlines()):]
                assistants = [r["text"] for r in added_rows if r.get("role") == "assistant"]
                users = [r["text"] for call in calls for r in call["ir"] if r.get("role") == "user"]
                # RFC-ASSERT §5.1-20, §5.4-02
                self.assertEqual((result.returncode, users, result.stdout, assistants),
                                 (124, [], b"", []) if cap < measured else
                                 (0, ["historical user", "tail"], b"budget accepted", ["budget accepted"]),
                                 result.stderr)

    # RFC §3.3-15 — 对同一实测水位，把乘积落在两侧的比例分别与其向下取整的绝对数对照。等值时以绝对阈值的实际行为为准，兼容 #5 待澄清的两种比较方式。
    def test_fractional_compaction_threshold_floors_on_both_sides_of_the_watermark(self):
        self.mask_contract_hook()
        self.script({"shell": "/bin/sh"})
        args = ("x" * 950,)
        measured = self.probe_context(args=args)
        maximum = 2048
        responses = self.root / "responses.json"
        responses.unlink()
        actual = {}
        for value in (measured - 1, measured, measured + 1,
                      (measured - 0.25) / maximum, (measured + 0.75) / maximum):
            with self.subTest(threshold=value):
                self.script({"max_tokens": maximum, "shell": "/bin/sh", "compact_threshold": value})
                self.success("-q", args=args)
                actual[value] = [[tool["name"] for tool in call["ir"][0]["tools"]]
                                 for call in self.records(self.calls)]
        below, equal, above = (actual[measured + delta] for delta in (-1, 0, 1))
        # RFC-ASSERT §3.3-15
        self.assertEqual((below, above), ([[], ["shell"]], [["shell"]]))
        # RFC-ASSERT §3.3-15
        self.assertEqual((actual[(measured - 0.25) / maximum], actual[(measured + 0.75) / maximum]),
                         (below, equal))

    # RFC §3.3-16 — 预算为 1 或 2 时，最后一轮若已给出终答则成功，仍需下一轮则停止。
    # RFC §5.4-02 — 每种上限均通过实发 Provider 请求数和退出码证明无额外推理。
    def test_last_permitted_turn_can_complete_but_cannot_open_another_request(self):
        self.mask_contract_hook()
        for cap in (1, 2):
            for completed in (False, True):
                with self.subTest(cap=cap, completed=completed):
                    self.script({"shell": "/bin/sh", "max_turns": cap})
                    pending = [tool_frames("printf 'tool result'", f"turn-{n}") for n in range(cap)]
                    last = text_frames("completed at limit") if completed else pending[-1]
                    # Queue an extra success so an illegal request is recorded and can be identified.
                    self.respond(*pending[:-1], last, text_frames("unexpected turn"))
                    result = self.invoke("-q", "--no-compact")
                    calls = self.records(self.calls)
                    final_ir = calls[-1]["ir"]
                    # RFC-ASSERT §3.3-16, §5.4-02
                    self.assertEqual((result.returncode, len(calls), result.stdout),
                                     (0, cap, b"completed at limit") if completed else (124, cap, b""),
                                     result.stderr)
                    if cap == 2:
                        # RFC-ASSERT §3.3-16
                        self.assertEqual([r["text"].splitlines()[-1] for r in final_ir if r.get("role") == "tool"],
                                         ["tool result"])

    # RFC §5.1-21 — 本轮工具调用报告的 usage 进入再推理水位。加法超出 uint64 时，不能回绕到低水位。
    # RFC §5.4-02 — 超限只熔断下一次推理；已结束的最终回复照常交付。
    def test_large_provider_usage_blocks_only_the_next_inference(self):
        self.mask_contract_hook()
        self.script({"shell": "/bin/sh", "max_tokens": 1024})
        for input_tokens in (1500, 2**64 - 5):
            with self.subTest(input_tokens=input_tokens):
                usage = {"input_tokens": input_tokens, "output_tokens": 10}
                self.respond(text_frames("already complete", usage=usage))
                final = self.invoke("-q", "--no-compact")
                # RFC-ASSERT §5.1-21
                self.assertEqual((final.returncode, len(self.records(self.calls)), final.stdout),
                                 (0, 1, b"already complete"), final.stderr)

                self.respond(tool_frames("printf 'pending tool result'", "pending", usage=usage),
                             text_frames("unexpected turn"))
                pending = self.invoke("-q", "--no-compact")
                # RFC-ASSERT §5.1-21, §5.4-02
                self.assertEqual((pending.returncode, len(self.records(self.calls)), pending.stdout),
                                 (124, 1, b""), pending.stderr)
