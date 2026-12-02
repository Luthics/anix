"""Exercise the configured full-compaction path and its failure boundaries."""
import json
import signal
import socket
import subprocess
import sys

from offline_app import OfflineApp
from test_history import text_frames


class Compaction(OfflineApp):
    def respond(self, *requests):
        (self.root / "responses.json").write_text(json.dumps(requests))

    # RFC §5.1-25 — 内置摘要请求携带完整历史和触发压缩的新输入，无工具能力。正常请求恢复原工具并使用新摘要。
    # RFC §7.1-03 — 分别设置摘要 Provider 和摘要模型，用实际请求区分默认路由、仅覆写 Provider 和同时覆写模型。
    # RFC §8.2-22 — 同一 Provider 的摘要保留历史 opaque，换摘要 Provider 时只传可移植历史，旧 WAL 前缀仍可读取。
    # RFC §4.1-10 — 摘要不作为本轮最终交付，stdout 只含第二次普通推理完成的回答。
    def test_builtin_compactor_routes_the_full_window_to_the_configured_provider(self):
        self.mask_contract_hook()
        self.script({"shell": "/bin/sh", "model": "session-model"}, prompt="frozen system")
        opaque = {"vendor": ["state", 42]}
        history = text_frames("old answer")
        history.insert(-1, {"type": "opaque", "data": opaque})
        self.respond(history)
        self.success("-q", "-c", self.wal, "--no-compact", args=("old user",))
        prefix = self.wal.read_bytes()

        cases = (("", "first", "session-model"),
                 ('provider="second"', "second", "session-model"),
                 ('provider="second"\nmodel="summary-model"', "second", "summary-model"))
        for config, provider, model in cases:
            with self.subTest(provider=provider, model=model):
                self.configure(extra=f"[compact]\n{config}")
                self.wal.write_bytes(prefix)
                self.respond(text_frames("internal compact summary"), text_frames("ordinary final answer"))
                result = self.success("-q", "-c", self.wal, "--compact-threshold", "1", args=("trigger user",))
                summary, normal = self.records(self.calls)
                compact_ir, normal_ir = summary["ir"], normal["ir"]
                # RFC-ASSERT §7.1-03
                self.assertEqual([(call["provider_bin"], call["model"]) for call in (summary, normal)],
                                 [(provider, model), ("first", "session-model")])
                # RFC-ASSERT §5.1-25
                self.assertEqual((compact_ir[0]["tools"], [(r["role"], r["text"]) for r in compact_ir[1:-1]],
                                  compact_ir[-1]["role"], [t["name"] for t in normal_ir[0]["tools"]],
                                  [(r["role"], r["text"]) for r in normal_ir[1:]]),
                                 ([], [("system", "frozen system"), ("user", "old user"),
                                       ("assistant", "old answer"), ("user", "trigger user")], "user", ["shell"],
                                  [("system", "frozen system"),
                                   ("user", "<checkpoint>\ninternal compact summary\n</checkpoint>")]))
                original = [r["provider_opaque"] for r in self.records(self.wal) if "provider_opaque" in r]
                # RFC-ASSERT §8.2-22
                self.assertEqual((compact_ir[3].get("provider_opaque"), original, self.wal.read_bytes().startswith(prefix)),
                                 (opaque if provider == "first" else None, [opaque], True))
                # RFC-ASSERT §4.1-10
                self.assertEqual(result.stdout, b"ordinary final answer")

    # RFC §7.1-05 — 内联 prompt 的边缘空白和多字节正文在实际摘要请求中保留。
    # RFC §7.1-06 — ~/ 文件里的同一内容产生等价请求，摘要指令只发给摘要 Provider，也不作为历史写入 WAL。
    def test_builtin_compactor_uses_inline_and_home_file_prompts_only_for_the_summary(self):
        self.mask_contract_hook()
        prompt = "  保存这段\n\n  保留缩进\n"
        name = "compaction-prompt.txt"
        (self.root / name).write_bytes(prompt.encode())
        self.script(prompt="ordinary system")
        self.success("-q", "-c", self.wal, "--no-compact", args=("prior context",))
        prefix = self.wal.read_bytes()
        for option in (f"prompt={json.dumps(prompt, ensure_ascii=False)}", f'prompt_file="~/{name}"'):
            with self.subTest(option=option):
                self.configure(extra=f'[compact]\nprovider="second"\n{option}')
                self.wal.write_bytes(prefix)
                self.respond(text_frames("summary data"), text_frames("ordinary data"))
                self.success("-q", "-c", self.wal, "--compact-threshold", "1", args=("current input",))
                summary, normal = self.records(self.calls)
                stored = self.records(self.wal)
                # RFC-ASSERT §7.1-05, §7.1-06
                self.assertEqual((summary["provider_bin"], summary["ir"][-1]["role"], summary["ir"][-1]["text"],
                                  any(prompt in r.get("text", "") for r in normal["ir"] + stored)),
                                 ("second", "user", prompt, False))

    # RFC §7.1-07 — #116 在同一份历史上交叉配置内联、可读文件、缺失文件和两种并存。启动即拒绝时不得启动驱动、压缩器或改写 WAL。
    # RFC §5.1-35 — 同一阈值分别触发外部和内置摘要。成功时对照所选程序的完整 stdin、返回的摘要、持久化检查点和普通推理。
    def test_full_compaction_prompt_sources_report_validation_and_wire_delivery(self):
        self.mask_contract_hook()
        self.script(prompt="ordinary frozen system")
        self.respond(text_frames("seed assistant"))
        self.success("-q", "-c", self.wal, "--no-compact", args=("seed user",))
        seed = self.wal.read_bytes()
        inline, file_text = "INLINE_SENTINEL_116", "FILE_SENTINEL_116"
        (self.root / "present.txt").write_text(file_text)
        compactor = self.root / "summarize"
        compactor.write_text("#!/bin/sh\ncat > external-input\nprintf external-summary\n")
        compactor.chmod(0o700)
        external_input = self.root / "external-input"
        inline_option = f'prompt="{inline}"'
        present, missing = 'prompt_file="~/present.txt"', 'prompt_file="~/missing.txt"'
        variants = (("无配置提示", []), ("内联", [inline_option]), ("文件", [present]), ("缺失文件", [missing]),
                    ("内联+文件", [inline_option, present]), ("内联+缺失文件", [inline_option, missing]))
        outcomes = []
        for external in (True, False):
            observed = []
            for name, prompt_config in variants:
                with self.subTest(external=external, prompt=name):
                    self.wal.write_bytes(seed)
                    external_input.unlink(missing_ok=True)
                    settings = ["[compact]", 'provider="second"', *prompt_config]
                    if external:
                        settings.append(f"bin={json.dumps(str(compactor))}")
                    self.configure(extra="\n".join(settings))
                    summary = "external-summary" if external else "provider-summary"
                    responses = [] if external else [text_frames(summary)]
                    self.respond(*responses, text_frames("final answer"))
                    result = self.invoke("-q", "-c", self.wal, "--compact-threshold", "1", args=("trigger user",))
                    calls = self.records(self.calls) if self.calls.exists() else []
                    wal = self.records(self.wal)
                    checkpoints = [i for i, r in enumerate(wal) if r["type"] == "checkpoint"]
                    if not prompt_config or (not external and name in ("内联", "文件")):
                        self.assertEqual(result.returncode, 0, result.stderr)
                    if result.returncode == 2:
                        self.assertEqual((calls, external_input.exists(), self.wal.read_bytes(), result.stdout,
                                          b"prompt" in result.stderr), ([], False, seed, b"", True), result.stderr)
                        disposition = "启动拒绝"
                        if b"mutually exclusive" in result.stderr:
                            disposition += "，报告两项互斥"
                    elif result.returncode:
                        # A read failure during compaction can follow the triggering user message.
                        # The previously committed history must survive without a bogus checkpoint.
                        self.assertEqual((b"prompt" in result.stderr, result.stdout, calls, external_input.exists(),
                                          checkpoints, self.wal.read_bytes().startswith(seed)),
                                         (True, b"", [], False, [], True), result.stderr)
                        disposition = "运行时拒绝"
                    else:
                        self.assertEqual([c["provider_bin"] for c in calls],
                                         ["first"] if external else ["second", "first"])
                        self.assertEqual(external_input.exists(), external)
                        captured = self.records(external_input) if external else calls[0]["ir"]
                        wire = json.dumps(captured, ensure_ascii=False)
                        earlier = [(r.get("role"), r.get("text")) for r in captured[1:]]
                        history = [("system", "ordinary frozen system"), ("user", "seed user"),
                                   ("assistant", "seed assistant"), ("user", "trigger user")]
                        self.assertEqual([m for m in earlier if m in history], history)
                        checkpoint, = checkpoints
                        persisted = wal[checkpoint + 2]
                        # RFC-ASSERT §5.1-35
                        self.assertEqual((captured[0]["tools"], persisted["role"], summary in persisted["text"],
                                          calls[-1]["ir"][-1]["text"], result.stdout, self.wal.read_bytes().startswith(seed)),
                                         ([], "user", True, persisted["text"], b"final answer", True))
                        markers = [label for label, marker in (("内联", inline), ("文件", file_text)) if marker in wire]
                        if not external and name in ("内联", "文件"):
                            # RFC-ASSERT §7.1-07
                            self.assertEqual(markers, [name])
                        normal = json.dumps(calls[-1]["ir"], ensure_ascii=False)
                        self.assertTrue(all(marker not in normal for marker in (inline, file_text)))
                        disposition = "收到" + ("和".join(markers) if markers else "零个配置标记")
                    observed.append(f"{name}={disposition}({result.returncode})")
            outcomes.append(("外部程序 " if external else "内置 Provider ") + "，".join(observed))
        self.issue_observations = {116: "。 ".join(outcomes)}
        print(self.issue_observations[116], flush=True)

    # RFC §7.1-08 — 同一提示路径先缺失或被目录占用，随后修复成有效 UTF-8 文件；恢复进程只把修复后的正文发给摘要 Provider。
    # RFC §5.2-67 — 失败不得发布半个 checkpoint。修复后不回滚 WAL，沿实际落盘的完整历史重试，旧闭合叶仍可独立续跑。
    def test_repaired_compaction_prompt_resumes_the_failed_wal_and_preserves_its_old_leaf(self):
        self.mask_contract_hook()
        self.script(prompt="frozen system")
        self.respond(text_frames("seed answer"))
        self.success("-q", "-c", self.wal, "--no-compact", args=("seed user",))
        seed = self.wal.read_bytes()
        old_leaf = self.records(self.wal)[-1]["id"]
        fixed_prompt = "  repaired prompt\n第二行\t"
        for kind in ("missing", "directory"):
            with self.subTest(original_path=kind):
                path = self.root / f"repair-{kind}.txt"
                self.configure(extra=f'[compact]\nprovider="second"\nprompt_file="~/{path.name}"')
                if kind == "directory":
                    path.mkdir()
                wal = self.root / f"repair-{kind}.wal"
                wal.write_bytes(seed)
                self.respond(text_frames("summary after repair"), text_frames("recovered answer"))
                failed = self.invoke("-q", "-c", wal, "--compact-threshold", "1", args=("failed input",))
                after_failure = wal.read_bytes()
                records = self.records(wal)
                fsck = subprocess.run([self.binary, "fsck", wal], env=self.env, capture_output=True, timeout=5)
                # RFC-ASSERT §5.2-67
                self.assertEqual((failed.returncode != 0, str(path).encode() in failed.stderr, failed.stdout,
                                  self.calls.exists(), after_failure.startswith(seed), fsck.returncode,
                                  [r for r in records if r["type"] == "checkpoint"]),
                                 (True, True, b"", False, True, 0, []), (failed.stderr, fsck.stderr))
                # A validator may fail before recording the user. If the user was recorded,
                # the next process must recover it exactly once from this same WAL.
                committed = [(r["role"], r["text"]) for r in records if r["type"] == "message"]
                if kind == "directory":
                    path.rmdir()
                path.write_bytes(fixed_prompt.encode())
                repaired = self.success("-q", "-c", wal, "--compact-threshold", "1", args=("after repair",))
                summary, normal = self.records(self.calls)
                # RFC-ASSERT §7.1-08, §5.2-67
                self.assertEqual(([c["provider_bin"] for c in (summary, normal)],
                                  [(r["role"], r["text"]) for r in summary["ir"][1:]],
                                  [(r["role"], r["text"]) for r in normal["ir"][1:]], repaired.stdout),
                                 (["second", "first"], committed + [("user", "after repair"), ("user", fixed_prompt)],
                                  [("system", "frozen system"), ("user", "<checkpoint>\nsummary after repair\n</checkpoint>")],
                                  b"recovered answer"))
                snapshot = wal.read_bytes()
                self.assertTrue(snapshot.startswith(after_failure))
                self.assertEqual(sum(r["type"] == "checkpoint" for r in self.records(wal)), 1)
                self.respond(text_frames("old branch answer"))
                self.success("-q", "-c", wal, "--leaf", str(old_leaf), "--no-compact", args=("old branch",))
                old_request, = self.records(self.calls)
                # RFC-ASSERT §5.2-67
                self.assertEqual(([(r["role"], r["text"]) for r in old_request["ir"][1:]], wal.read_bytes().startswith(snapshot)),
                                 ([("system", "frozen system"), ("user", "seed user"), ("assistant", "seed answer"),
                                   ("user", "old branch")], True))

    # RFC §5.1-26 — 同时配置可用外部程序和摘要 Provider，始终由外部程序处理完整的无工具历史。
    # RFC §5.2-55 — 外部程序非零退出时，候选摘要不进入任何检查点，已提交 WAL 前缀仍可回放。
    def test_external_compactor_has_priority_and_failed_output_cannot_commit(self):
        self.mask_contract_hook()
        self.script({"shell": "/bin/sh"}, prompt="system from original section")
        self.respond(text_frames("existing assistant"))
        self.success("-q", "-c", self.wal, "--no-compact", args=("existing user",))
        prefix = self.wal.read_bytes()

        binary = self.root / "summarize"
        self.configure(extra=f'[compact]\nprovider="second"\nmodel="offline-summary"\nbin="{binary}"')
        summary = "external candidate summary"
        for status in (0, 7):
            with self.subTest(exit_status=status):
                binary.write_text(f"#!/bin/sh\ncat > compact-input\nprintf '%s' '{summary}'\nexit {status}\n")
                binary.chmod(0o700)
                self.wal.write_bytes(prefix)
                self.respond(text_frames("normal after external summary"))
                result = self.invoke("-q", "-c", self.wal, "--compact-threshold", "1", args=("trigger input",))
                captured = self.records(self.root / "compact-input")
                calls = self.records(self.calls) if self.calls.exists() else []
                saved = self.records(self.wal)
                # RFC-ASSERT §5.1-26
                self.assertEqual((captured[0]["tools"], [(r["role"], r.get("text")) for r in captured[1:]],
                                  [call["provider_bin"] for call in calls]),
                                 ([], [("system", "system from original section"), ("user", "existing user"),
                                       ("assistant", "existing assistant"), ("user", "trigger input")],
                                  [] if status else ["first"]), result.stderr)
                checkpoint = [row for row in saved if row["type"] == "checkpoint"]
                stored_summary = [row["text"] for row in saved if summary in row.get("text", "")]
                # RFC-ASSERT §5.2-55
                self.assertEqual((result.returncode, self.wal.read_bytes().startswith(prefix), len(checkpoint),
                                  stored_summary, result.stdout),
                                 (1, True, 0, [], b"") if status else
                                 (0, True, 1, [f"<checkpoint>\n{summary}\n</checkpoint>"], b"normal after external summary"))
        self.success("-q", "-c", self.wal, "--no-compact", args=("resume old section",))
        resumed, = self.records(self.calls)
        # RFC-ASSERT §5.2-55
        self.assertEqual([r["text"] for r in resumed["ir"] if r.get("role") == "assistant"], ["existing assistant"])

    # RFC §5.1-27 — 内置 Provider 已发出部分摘要、随后不可重试地失败，普通推理不能从部分摘要继续。
    # RFC §8.4-30 — 发送的部分文本不产生 compact 提交事件，失败保留在 Provider 错误 Trace。
    def test_terminal_builtin_compactor_failure_leaves_the_previous_section_replayable(self):
        self.mask_contract_hook()
        self.configure(extra='[compact]\nprovider="second"')
        self.success("-q", "-c", self.wal, "--no-compact", args=("durable input",))
        prefix = self.wal.read_bytes()
        self.respond([{"type": "text_delta", "text": "UNCOMMITTED_SUMMARY"},
                      {"type": "error", "code": "rejected", "message": "summary rejected", "retryable": False}])
        failed = self.invoke("-q", "-c", self.wal, "--compact-threshold", "1", args=("attempt compact",))
        compact, = self.records(self.calls)
        events = self.records(self.trace)
        types = [event["type"] for event in events]
        # RFC-ASSERT §8.4-30
        self.assertEqual(("provider_error" in types, types.count("compact")), (True, 0))
        self.respond(text_frames("replayed without a checkpoint"))
        repaired = self.success("-q", "-c", self.wal, "--no-compact", args=("resume after failure",))
        resumed, = self.records(self.calls)
        # RFC-ASSERT §5.1-27
        self.assertEqual((failed.returncode, failed.stdout, compact["provider_bin"], compact["ir"][0]["tools"],
                          self.wal.read_bytes().startswith(prefix), any(r["type"] == "checkpoint" for r in self.records(self.wal)),
                          [r["text"] for r in resumed["ir"] if r.get("role") == "assistant"], repaired.stdout),
                         (1, b"", "second", [], True, False, ["answer"], b"replayed without a checkpoint"))

    # RFC §5.3-19 — 外部摘要器已读到请求、尚未完成时，SIGINT 和 SIGTERM 都须先向活跃子进程组转发 SIGTERM。
    # RFC §5.3-20 — 两种中断均以对应状态退出，不提交已经开始输出的摘要，现有 WAL 仍可续跑。
    def test_signals_send_term_to_the_active_external_compactor(self):
        self.mask_contract_hook()
        self.success("-q", "-c", self.wal, "--no-compact", args=("history before signal",))
        prefix = self.wal.read_bytes()
        binary = self.root / "summarize"
        binary.write_text(f"#!{sys.executable}\n" + '''
from pathlib import Path
import signal
import socket
import sys

def stop(*args):
    Path("compactor-saw-term").touch()
    sys.exit(0)

signal.signal(signal.SIGTERM, stop)
sys.stdin.buffer.read()
print("partial before the signal", flush=True)
with socket.socket(socket.AF_UNIX) as peer:
    peer.connect("compact.sock")
    peer.sendall(b"ready")
    peer.recv(1)
''')
        binary.chmod(0o700)
        self.configure(extra=f'[compact]\nbin="{binary}"')
        marker = self.root / "compactor-saw-term"
        socket_path = self.root / "compact.sock"
        for sig in (signal.SIGINT, signal.SIGTERM):
            with self.subTest(signal=sig.name):
                self.wal.write_bytes(prefix)
                marker.unlink(missing_ok=True)
                socket_path.unlink(missing_ok=True)
                self.calls.unlink(missing_ok=True)
                with socket.socket(socket.AF_UNIX) as listener:
                    listener.bind(str(socket_path))
                    listener.listen()
                    listener.settimeout(6)
                    argv = [self.binary, "-q", "-c", self.wal, "--compact-threshold", "1", self.agent, "--", "compact now"]
                    with subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as core:
                        try:
                            peer, _ = listener.accept()
                            with peer, peer.makefile("rb") as fixture:
                                peer.settimeout(6)
                                self.assertEqual(fixture.read(5), b"ready")
                                core.send_signal(sig)
                                stdout, stderr = core.communicate(timeout=7)
                        finally:
                            if core.poll() is None:
                                core.kill()
                                core.communicate(timeout=4)
                saved = self.records(self.wal)
                # RFC-ASSERT §5.3-20
                self.assertEqual((core.returncode, stdout, self.calls.exists(), self.wal.read_bytes().startswith(prefix),
                                  any(row["type"] == "checkpoint" for row in saved)),
                                 (128 + sig.value, b"", False, True, False), stderr)
                self.success("-q", "-c", self.wal, "--no-compact", args=("resume after interruption",))
                resumed, = self.records(self.calls)
                # RFC-ASSERT §5.3-20
                self.assertEqual([r["text"] for r in resumed["ir"] if r.get("role") == "assistant"], ["answer"])
                # RFC-ASSERT §5.3-19
                self.assertTrue(marker.exists(), f"{sig.name} did not reach the compactor as SIGTERM")
