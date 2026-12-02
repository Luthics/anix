"""Exercise WAL evolution, real tail folds and checkpoints across independent process lifetimes."""
import json
import os
from pathlib import Path
import shlex
import signal
import socket
import subprocess
import sys
import tempfile

from offline_app import OfflineApp


def tool_frames(cmd, name, *, usage=None):
    measured = {"input_tokens": 23, "output_tokens": 5} if usage is None else usage
    return [{"type": "tool_call", "name": "shell", "id": name, "arguments": {"cmd": cmd}},
            {"type": "usage", **measured},
            {"type": "done", "finish_reason": "tool_calls"}]


def text_frames(text, *, usage=None):
    measured = {"input_tokens": 7, "output_tokens": 3} if usage is None else usage
    return [{"type": "text_delta", "text": text}, {"type": "usage", **measured},
            {"type": "done", "finish_reason": "stop"}]


def aclr_command(*args):
    return shlex.join([os.environ["ANIX_RFC_ACLR"], *args])


def tool_names(requests):
    return [[tool["name"] for tool in request["ir"][0]["tools"]] for request in requests]


USAGE_FIELDS = ("input_tokens", "output_tokens", "cached_tokens", "cache_write_tokens", "reasoning_tokens")


def metered(*amounts):
    return dict(zip(USAGE_FIELDS, amounts, strict=True))


def sum_usage(*reports):
    return {field: sum(report[field] for report in reports) for field in USAGE_FIELDS}


class History(OfflineApp):
    def use_external_compactor(self, summary):
        compact = self.root / "summarize"
        compact.write_text(f"#!/bin/sh\ncat > compact-input\nprintf '%s' {shlex.quote(summary)}\n")
        compact.chmod(0o700)
        self.configure(extra=f'[compact]\nbin="{compact}"')

    def checkpoint_with_last_turn(self, last_turn):
        self.script({"shell": "/bin/sh"})
        self.use_external_compactor("high anchor summary")
        self.success("-q", "-c", self.wal, "--no-compact", args=("before checkpoint",))
        old_leaf = self.records(self.wal)[-1]["id"]
        self.success("-q", "-c", self.wal, "--compact-threshold", "1", args=("make checkpoint",))
        rows = self.records(self.wal)
        checkpoint, = [i for i, row in enumerate(rows) if row["type"] == "checkpoint"]
        # Shift only the active checkpoint section. Node IDs, parents and all
        # relative turn distances come from Core, including the frozen system.
        offset = last_turn - rows[-1]["turn_id"]
        for row in rows[checkpoint:]:
            row["turn_id"] += offset
        self.wal.write_bytes(b"".join(json.dumps(row).encode() + b"\n" for row in rows))
        check = subprocess.run([self.binary, "fsck", self.wal], env=self.env, capture_output=True, timeout=5)
        self.assertEqual(check.returncode, 0, check.stderr)
        return old_leaf

    # RFC §5.1-30 — 将真实检查点调整到还剩四个 turn_id。用户、工具调用、工具结果和最终回复恰好用完四个锚点。
    # RFC §8.1-15 — 两次真实请求中的 turn_id 与 WAL 精确相等，工具正文的十进制锚点及关联 ID 也必须相符。
    # RFC §5.2-03 — 子 WAL 继承父检查点的大编号；向子文件追加不会改写父文件。
    def test_fork_uses_the_last_four_turn_ids_for_one_complete_tool_exchange(self):
        maximum = (1 << 64) - 1
        self.checkpoint_with_last_turn(maximum - 4)
        parent = self.wal.read_bytes()
        child = self.root / "high-turn-child.wal"
        fork = subprocess.run([self.binary, "fork", self.wal, "-o", child], env=self.env, capture_output=True, timeout=5)
        self.assertEqual(fork.returncode, 0, fork.stderr)
        (self.root / "responses.json").write_text(json.dumps([
            tool_frames("printf proof", "high-call"), text_frames("last answer"),
        ]))
        out = self.success("-q", "-c", child, "--no-compact", args=("last exchange",))
        first, second = self.records(self.calls)
        committed = [row for row in self.records(child) if row["type"] == "message"]
        expected = list(zip(("user", "assistant", "tool", "assistant"), range(maximum - 3, maximum + 1)))
        # RFC-ASSERT §5.1-30, §5.2-03
        self.assertEqual(([(r["role"], r["turn_id"]) for r in committed], self.wal.read_bytes() == parent, out.stdout),
                         (expected, True, b"last answer"))
        tool = second["ir"][-1]
        anchored = f"[t{maximum - 1}] exit=0\nproof"
        # RFC-ASSERT §8.1-15
        self.assertEqual((first["ir"][-1]["turn_id"], [(r["role"], r["turn_id"]) for r in second["ir"][-3:]],
                          tool["tool_call_id"], tool["text"], committed[2]["text"]),
                         (maximum - 3, expected[:3], "high-call", anchored, anchored))

    # RFC §5.1-31 — MAX 已被普通 assistant 占用时，三种恢复路径都不能继续派发或落下复用锚点的消息。
    # RFC §5.2-18 — 同文件的较早闭合叶仍能按自己的父链继续分配 turn_id；已耗尽的兄弟不污染它。
    def test_exhausted_turn_anchor_stops_only_its_selected_lineage(self):
        maximum = (1 << 64) - 1
        earlier = self.checkpoint_with_last_turn(maximum)
        source = self.wal.read_bytes()
        final_leaf = self.records(self.wal)[-1]["id"]
        earlier_copy = self.root / "earlier.wal"
        earlier_copy.write_bytes(source)
        self.success("-q", "-c", earlier_copy, "--leaf", str(earlier), "--no-compact", args=("earlier branch",))
        retained = self.records(self.calls)[0]["ir"]
        exchange = [r for r in retained if r.get("role") in ("user", "assistant")]
        answer = self.records(earlier_copy)[-1]
        # RFC-ASSERT §5.2-18
        self.assertEqual(([r["text"] for r in exchange], [r["turn_id"] for r in exchange[:2]],
                          2 < exchange[-1]["turn_id"] < answer["turn_id"] <= maximum),
                         (["before checkpoint", "answer", "earlier branch"], [1, 2], True))

        for mode in ("default", "explicit", "fork"):
            with self.subTest(mode=mode):
                path = self.root / (mode + ".wal")
                if mode == "fork":
                    fork = subprocess.run([self.binary, "fork", self.wal, "--leaf", str(final_leaf), "-o", path],
                                          env=self.env, capture_output=True, timeout=5)
                    self.assertEqual(fork.returncode, 0, fork.stderr)
                else:
                    path.write_bytes(source)
                before = path.read_bytes()
                options = ("--leaf", str(final_leaf)) if mode == "explicit" else ()
                result = self.invoke("-q", "-c", path, *options, "--no-compact", args=("out of turn IDs",))
                after = path.read_bytes()
                appended = after[len(before):].splitlines()
                new_turns = [r["turn_id"] for r in map(json.loads, appended) if "turn_id" in r]
                # RFC-ASSERT §5.1-31
                self.assertEqual((result.returncode != 0, self.calls.exists(), after.startswith(before), new_turns),
                                 (True, False, True, []), result.stderr)

    # RFC §5.2-49 — 保留真实初始化记录的完整行。可以拒绝或补齐残缺分节，正常请求必须从冻结 system 开始。
    def test_header_only_initialization_cannot_dispatch_without_a_frozen_system(self):
        self.mask_contract_hook()
        self.script(prompt="original initialized system")
        self.success("-q", "-c", self.wal, args=("discarded fixture input",))
        init, frozen, *_ = self.wal.read_bytes().splitlines(keepends=True)
        self.script(prompt="different system for recovery")
        for complete in (True, False):
            with self.subTest(complete=complete):
                before = init + frozen if complete else init
                self.wal.write_bytes(before)
                result = self.invoke("-q", "-c", self.wal, "--no-compact", args=("resume input",))
                calls = self.records(self.calls) if self.calls.exists() else []
                observed = [(r["role"], r["text"]) for c in calls for r in c["ir"][1:]]
                committed = self.records(self.wal)
                systems = [r for r in committed if r.get("role") == "system"]
                rejected = result.returncode != 0 and not calls and self.wal.read_bytes() == before
                expected_system = "original initialized system" if complete else (observed[0][1] if observed else "")
                issued = (result.returncode == 0 and len(calls) == 1 and
                          bool(expected_system.strip()) and
                          observed == [("system", expected_system), ("user", "resume input")] and
                          self.wal.read_bytes().startswith(before) and
                          [(r["id"], r["parent_id"], r["text"]) for r in systems] == [(2, 1, expected_system)])
                # RFC-ASSERT §5.2-49
                self.assertTrue(issued or (not complete and rejected), (result.returncode, observed, result.stderr))

    # RFC §5.2-50 — 用真实压缩得到检查点的三个完整记录边界。有效恢复只能得到原完整窗口或完整检查点窗口。
    # RFC §5.1-17 — 刷新的 system 必须与相同检查点的摘要一并进入后续推理。
    def test_partial_checkpoint_cannot_dispatch_a_half_rebuilt_context(self):
        self.mask_contract_hook()
        self.use_external_compactor("committed summary marker")
        self.script(prompt="old frozen system")
        self.success("-q", "-c", self.wal, "--no-compact", args=("original question",))
        self.script(prompt="refreshed system for checkpoint")
        self.success("-q", "-c", self.wal, "--compact-threshold", "1", args=("create checkpoint",))
        lines = self.wal.read_bytes().splitlines(keepends=True)
        rows = [json.loads(line) for line in lines]
        checkpoint, = [i for i, row in enumerate(rows) if row["type"] == "checkpoint"]
        self.assertEqual([(row.get("role"), row.get("text")) for row in rows[checkpoint + 1:checkpoint + 3]],
                         [("system", "refreshed system for checkpoint"),
                          ("user", "<checkpoint>\ncommitted summary marker\n</checkpoint>")])
        older = [(row["role"], row["text"]) for row in rows[:checkpoint] if "role" in row]
        newer = [("system", "refreshed system for checkpoint"),
                 ("user", "<checkpoint>\ncommitted summary marker\n</checkpoint>")]
        for kept in range(4):
            with self.subTest(checkpoint_records=kept):
                before = b"".join(lines[:checkpoint + kept])
                self.wal.write_bytes(before)
                result = self.invoke("-q", "-c", self.wal, "--no-compact", args=("probe after interruption",))
                calls = self.records(self.calls) if self.calls.exists() else []
                actual = [(r["role"], r["text"]) for c in calls for r in c["ir"][1:]]
                candidates = [older] if kept == 0 else [newer] if kept == 3 else [older, newer]
                accepted = (result.returncode == 0 and len(calls) == 1 and
                            self.wal.read_bytes().startswith(before) and any(
                                actual == context + [("user", "probe after interruption")] for context in candidates))
                rejected = result.returncode != 0 and not calls and self.wal.read_bytes() == before
                # RFC-ASSERT §5.2-50, §5.1-17
                self.assertTrue(accepted or (kept in (1, 2) and rejected),
                                (result.returncode, actual, result.stderr))

    # RFC §8.3-04 — 压缩器成功、但重建 system 的钩子失败时，Core 不调度普通推理并退出 1。
    # RFC §5.1-18 — 刷新失败不提交新分节；下一次续跑保留原冻结 system 和已提交答复。
    def test_failed_checkpoint_hook_never_publishes_a_new_context(self):
        self.mask_contract_hook()
        self.use_external_compactor("summary should stay uncommitted")
        self.script(prompt="frozen before refresh")
        self.success("-q", "-c", self.wal, "--no-compact", args=("durable question",))
        prefix = self.wal.read_bytes()
        self.script(prompt="new prompt must not freeze")
        hook = self.root / "hooks/pre-context.d/20-fail-refresh"
        hook.parent.chmod(0o700)
        hook.write_text("#!/bin/sh\ncat >/dev/null\n: > hook-ran\nprintf 'refresh failed' >&2\nexit 7\n")
        hook.chmod(0o700)
        result = self.invoke("-q", "-c", self.wal, "--compact-threshold", "1", args=("attempt checkpoint",))
        # RFC-ASSERT §8.3-04
        self.assertEqual((result.returncode, result.stdout, self.calls.exists(), (self.root / "hook-ran").exists(),
                          (self.root / "compact-input").exists()), (1, b"", False, True, True), result.stderr)
        events = self.records(self.trace)
        rows = self.records(self.wal)
        preserved = self.wal.read_bytes().startswith(prefix)
        hook.unlink()
        self.success("-q", "-c", self.wal, "--no-compact", args=("resume after rejected refresh",))
        resumed, = self.records(self.calls)
        # RFC-ASSERT §5.1-18
        self.assertEqual((preserved, any(e["type"] == "compact" for e in events),
                          any(row["type"] == "checkpoint" for row in rows),
                          [r["text"] for r in resumed["ir"] if r.get("role") == "system"],
                          [r["text"] for r in resumed["ir"] if r.get("role") == "assistant"],
                          any("summary should stay uncommitted" in row.get("text", "") for row in resumed["ir"])),
                         (True, False, False, ["frozen before refresh"], ["answer"], False))

    # RFC §5.2-51 — 第一份压缩后 IR 已到达 Provider、尚无回复时强杀 Core。新进程从已提交分节续跑，WAL 前缀保持。
    def test_killed_core_reopens_the_completed_checkpoint(self):
        self.mask_contract_hook()
        self.use_external_compactor("stable after kill")
        self.script(prompt="original frozen before kill")
        self.success("-q", "-c", self.wal, "--no-compact", args=("initial question",))
        self.script(prompt="stable refreshed system")
        peer = self.root / "first"
        normal = peer.read_text()
        captured = self.root / "held-request"
        with tempfile.TemporaryDirectory(dir="/tmp") as directory, socket.socket(socket.AF_UNIX) as listener:
            gate = str(Path(directory) / "capture")
            listener.bind(gate)
            listener.listen()
            listener.settimeout(6)
            peer.write_text(f"""#!{sys.executable}
import socket, sys
from pathlib import Path
Path("held-request").write_bytes(sys.stdin.buffer.read())
with socket.socket(socket.AF_UNIX) as gate:
    gate.connect({gate!r})
    gate.recv(1)
""")
            argv = [self.binary, "-q", "-c", self.wal, "--compact-threshold", "1", self.agent, "--", "trigger compact"]
            with subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE) as core:
                try:
                    peer_gate, _ = listener.accept()
                    with peer_gate:
                        before = self.wal.read_bytes()
                        in_flight = self.records(captured)
                        core.kill()
                        stdout, stderr = core.communicate(timeout=6)
                finally:
                    if core.poll() is None:
                        core.kill()
                        core.communicate(timeout=5)

        verified = subprocess.run([self.binary, "fsck", self.wal], cwd=self.root, env=self.env,
                                  stdin=subprocess.DEVNULL, capture_output=True, timeout=6)
        peer.write_text(normal)
        self.success("-q", "-c", self.wal, "--no-compact", args=("first input after kill",))
        resumed, = self.records(self.calls)
        old_rows = [json.loads(line) for line in before.splitlines()]
        completed = [(r.get("role"), r.get("text")) for r in old_rows[-2:]]
        expected = [("system", "stable refreshed system"), ("user", "<checkpoint>\nstable after kill\n</checkpoint>")]
        # RFC-ASSERT §5.2-51
        self.assertEqual((core.returncode, stdout, verified.returncode, old_rows[-3]["type"], completed,
                          [(r["role"], r["text"]) for r in in_flight[1:]],
                          [(r["role"], r["text"]) for r in resumed["ir"][1:]], self.wal.read_bytes().startswith(before)),
                         (-signal.SIGKILL, b"", 0, "checkpoint", expected,
                          expected, [*expected, ("user", "first input after kill")], True), (stderr, verified.stderr))

    # RFC §1.4-01 — 用历史二进制原始 WAL，在当前 Core 连续重启两次并分别验收旧树的默认、显式叶。
    # RFC §1.4-04 — v0.3 的真实父链可在 v0.4 按公开选叶路径续写，旧版本内容和会话 ID 全部保留。
    # RFC §5.2-40 — 真实旧线性 WAL 和可选配置字段均可逆读；真实旧树的叶选择沿原有 parent_id。
    def test_historical_anix_wals_keep_their_prefix_session_and_selected_history(self):
        archives = Path(__file__).resolve().parents[1] / "fixtures/wal-history"
        for version, leaf, ancestor, partner in [
            ("v0.1.2", None, "historical answer v0.1", None),
            ("v0.2.0", None, "historical answer v0.2", None),
            ("v0.3.0", None, "historical answer v0.3", "right historical"),
            ("v0.3.0", 6, "historical answer v0.3", "left historical"),
        ]:
            with self.subTest(rfc=version, leaf=leaf):
                prefix = (archives / f"rfc-{version}.jsonl").read_bytes()
                historical = [json.loads(line) for line in prefix.splitlines()]
                expected_history = ["<args>old user input</args>", ancestor]
                if partner is not None:
                    expected_history.extend([f"<args>{partner} question</args>", f"{partner} answer"])
                self.wal.write_bytes(prefix)
                options = () if leaf is None else ("--leaf", str(leaf))
                old_parent = leaf if leaf is not None else historical[-1].get("id")
                for n in range(2):
                    prompt = f"current resume {n + 1}"
                    result = self.success("-q", "-c", self.wal, "--no-compact", *options, args=(prompt,))
                    call, = self.records(self.calls)
                    system = next(row["text"] for row in call["ir"] if row.get("role") == "system")
                    users = [r["text"] for r in call["ir"] if r.get("role") in ("user", "assistant")]
                    appended = self.wal.read_bytes()
                    records = self.records(self.wal)
                    first_new = records[len(prefix.splitlines())]
                    # RFC-ASSERT §1.4-01, §1.4-04, §5.2-40
                    self.assertEqual((system, users, call["env"]["ANIX_SESSION_ID"], result.stdout,
                                      appended.startswith(prefix), first_new.get("parent_id")),
                                     (historical[1]["text"], [*expected_history, prompt], historical[0]["session_id"],
                                      b"answer", True, old_parent))
                    prefix = appended
                    old_parent = records[-1].get("id")
                    expected_history.extend([prompt, "answer"])
                    options = ()

    # RFC §1.4-01 — 去掉树节点编号并注入旧 config 扩展字段；默认续跑仍重放线性历史，新消息写入末尾。
    # RFC §5.2-11 — v1 中的新增可选字段不妨碍重放，未知主版本则在调度前退出 2，保留原始文件字节。
    def test_linear_history_and_optional_fields_survive_but_future_major_is_rejected(self):
        self.success("-c", self.wal, args=("historic",))
        seed = self.records(self.wal)
        for kind in ("tree", "linear", "future"):
            with self.subTest(kind=kind):
                rows = [dict(row, optional_future_field={"kept": True}) for row in seed]
                rows[0]["config"] = dict(rows[0]["config"], legacy_setting=1)
                if kind == "linear":
                    for row in rows:
                        row.pop("id", None)
                        row.pop("parent_id", None)
                if kind == "future":
                    rows[0]["ir_version"] = 2
                before = b"".join(json.dumps(row).encode() + b"\n" for row in rows)
                self.wal.write_bytes(before)
                r = self.invoke("-c", self.wal, args=("new",))
                if kind == "future":
                    # RFC-ASSERT §5.2-11
                    self.assertEqual((r.returncode, self.calls.exists(), self.wal.read_bytes()), (2, False, before))
                else:
                    self.assertEqual(r.returncode, 0, r.stderr)
                    ir = self.records(self.calls)[0]["ir"]
                    # RFC-ASSERT §1.4-01, §5.2-11
                    self.assertEqual(([e["text"] for e in ir if e.get("role") in ("user", "assistant")],
                                      self.wal.read_bytes()[:len(before)]), (["historic", "answer", "new"], before))

    # RFC §5.2-33 — 对真实三工具轮枚举 0、1、2、3 个完整工具结果已落盘的恢复点。
    # RFC §5.2-36 — 未完成工具组必须整组丢弃，下一轮接到最后闭合祖先；已闭合组完整保留。
    def test_default_resume_rewinds_only_incomplete_tool_groups(self):
        self.script({"shell": "/bin/sh"})
        self.success("-q", "-c", self.wal, args=("clean history",))
        ids = ["batch-one", "batch-two", "batch-three"]
        frames = [tool_frames(f"printf tool-{i}", name)[0] for i, name in enumerate(ids)]
        responses = self.root / "responses.json"
        responses.write_text(json.dumps([
            [*frames, {"type": "done", "finish_reason": "tool_calls"}], text_frames("seed answer"),
        ]))
        self.success("-q", "-c", self.wal, args=("start the tool batch",))
        responses.unlink()

        lines = self.wal.read_bytes().splitlines(keepends=True)
        seed = [json.loads(line) for line in lines]
        call_index, = [i for i, row in enumerate(seed) if row.get("tool_calls")]
        calls = seed[call_index]
        results = seed[call_index + 1:call_index + 4]
        self.assertEqual([row.get("tool_call_id") for row in results], ids)
        closed_parent = calls["parent_id"]
        for count in range(len(ids) + 1):
            with self.subTest(persisted_tool_results=count):
                cutoff = call_index + 1 + count
                raw = b"".join(lines[:cutoff])
                latest = seed[cutoff - 1]["id"]
                complete = count == len(ids)
                self.wal.write_bytes(raw)
                selector = self.invoke("-q", "-c", self.wal, "--leaf", str(latest), args=("try strict",))
                # RFC-ASSERT §5.2-33
                self.assertEqual((selector.returncode, self.calls.exists()),
                                 ((0, True) if complete else (2, False)), selector.stderr)

                self.wal.write_bytes(raw)
                self.success("-q", "-c", self.wal, args=("resume now",))
                request = self.records(self.calls)[0]["ir"]
                replayed_calls = [tc["id"] for row in request for tc in row.get("tool_calls", [])]
                replayed_results = [row["tool_call_id"] for row in request if row.get("role") == "tool"]
                first_new = self.records(self.wal)[cutoff]
                # RFC-ASSERT §5.2-36
                self.assertEqual((replayed_calls, replayed_results, first_new["parent_id"], first_new.get("text"),
                                  first_new["id"] > latest, self.wal.read_bytes().startswith(raw)),
                                 (ids if complete else [], ids if complete else [],
                                  latest if complete else closed_parent, "resume now", True, True))

    # RFC §5.2-37 — 从真实 fork 和压缩写出两种分节头。只改 ir_version，fsck 和正常续跑均拒绝未来版本。
    def test_unknown_versions_in_branch_bases_and_checkpoints_fail_closed(self):
        def wal_command(*args):
            return subprocess.run([self.binary, *args], cwd=self.root, env=self.env,
                                  stdin=subprocess.DEVNULL, capture_output=True, timeout=8)

        self.script({"shell": "/bin/sh"})
        self.success("-q", "-c", self.wal, args=("ancestor",))
        child = self.root / "child.wal"
        fork = wal_command("fork", self.wal, "-o", child)
        self.assertEqual(fork.returncode, 0, fork.stderr)
        parent = self.wal.read_bytes()
        responses = self.root / "responses.json"
        responses.write_text(json.dumps([
            tool_frames(aclr_command("-s"), "compact-version"),
            text_frames("checkpoint version summary"),
            text_frames("checkpoint answer"),
        ]))
        comp_wal = self.root / "compact.wal"
        comp_wal.write_bytes(parent)
        self.success("-q", "-c", comp_wal, "--no-compact", args=("compact me",))
        responses.unlink()

        for path, kind in ((child, "branch_base"), (comp_wal, "checkpoint")):
            with self.subTest(section_type=kind):
                events = self.records(path)
                target, = [row for row in events if row["type"] == kind]
                self.assertEqual(target["ir_version"], 1)
                verified = wal_command("fsck", path)
                self.assertEqual(verified.returncode, 0, verified.stderr)
                target["ir_version"] = 2
                future = b"".join(json.dumps(row).encode() + b"\n" for row in events)
                path.write_bytes(future)
                verified = wal_command("fsck", path)
                resumed = self.invoke("-q", "-c", path, args=("future version",))
                # RFC-ASSERT §5.2-37
                self.assertEqual((verified.returncode != 0, resumed.returncode, self.calls.exists(),
                                  path.read_bytes(), self.wal.read_bytes()),
                                 (True, 2, False, future, parent), (verified.stderr, resumed.stderr))

    # RFC §5.1-04 — 从一个真实 tool 结果开始折叠，向前对齐至配对 assistant，并保留冻结系统提示。
    # RFC §5.1-15 — aclr -t 从真实 Shell 的控制侧信道触发折叠，验证手工与自动摘要均可持久化。
    # RFC §5.2-12 — fold.parent_id 指向保留的祖先；从新叶恢复看到摘要，显式恢复旧叶仍可重放原工具对。
    # RFC §8.4-05 — 对照本次追加的 WAL 节点，核实 fold Trace 的 node_id、parent_id 及自动摘要的使用量。
    # RFC §6.2-11 — 真实 aclr 分别传非空摘要或省略摘要。只有第二种会调用无工具摘要 Provider。
    # RFC §R5-09 — -t 实际触发 Core 写入摘要；手工摘要的 UTF-8 和内嵌空白保持原样。
    def test_tail_fold_realigns_tool_pair_preserves_prefix_and_keeps_old_leaf(self):
        self.script({"shell": "/bin/sh"})
        replies = self.root / "responses.json"
        for auto in (False, True):
            with self.subTest(auto=auto):
                self.wal.unlink(missing_ok=True)
                replies.write_text(json.dumps([tool_frames("printf ORIGINAL_TOOL", "original"), text_frames("OLD")]))
                self.success("-c", self.wal, args=("historic",))
                prefix = self.wal.read_bytes()
                old = self.records(self.wal)
                old_leaf = old[-1]["id"]
                old_tool, = [r for r in old if r.get("role") == "tool"]
                old_call, = [r for r in old if r.get("tool_calls")]
                frozen, = [r["text"] for r in old if r.get("role") == "system"]
                summary = "auto摘要" if auto else '手工摘要 "原始"\n\t下一行'
                arguments = [] if auto else [summary]
                cmd = aclr_command("-t", str(old_tool["turn_id"]), *arguments)
                responses = [tool_frames(cmd, "fold-request")]
                if auto:
                    responses.append(text_frames(summary))
                responses.append(text_frames("after-fold"))
                replies.write_text(json.dumps(responses))
                result = self.success("-c", self.wal, "--no-compact", args=("fold-now",))
                fold, = [r for r in self.records(self.wal) if r["type"] == "fold"]
                calls = self.records(self.calls)
                end_ir = calls[-1]["ir"]
                # RFC-ASSERT §6.2-11, §R5-09
                self.assertEqual((tool_names(calls), fold["summary"], result.stdout),
                                 ([["shell"], [], ["shell"]] if auto else [["shell"], ["shell"]],
                                  summary, b"after-fold"))
                # RFC-ASSERT §5.1-04, §5.1-15
                self.assertEqual((fold["from_turn"], fold["summary"], [r["text"] for r in end_ir if r.get("role") == "system"],
                                  [r for r in end_ir if r.get("role") == "tool"]),
                                 (old_call["turn_id"], summary, [frozen], []))
                # RFC-ASSERT §5.2-12
                self.assertEqual((fold["parent_id"], self.wal.read_bytes().startswith(prefix)),
                                 (old_call["parent_id"], True))
                event, = [e for e in self.records(self.trace) if e["type"] == "fold"]
                # RFC-ASSERT §8.4-05
                self.assertEqual((event["node_id"], event["parent_id"], event.get("fold_usage")),
                                 (fold["id"], fold["parent_id"], fold.get("fold_usage")))
                if auto:
                    # RFC-ASSERT §5.1-04
                    self.assertEqual([fold["fold_usage"][k] for k in ("input_tokens", "output_tokens")], [7, 3])
                replies.unlink()
                self.success("-c", self.wal, args=("replay-fold",))
                current = self.records(self.calls)[0]["ir"]
                self.success("-c", self.wal, "--leaf", str(old_leaf), args=("replay-old",))
                ancestor = self.records(self.calls)[0]["ir"]
                # RFC-ASSERT §5.2-12
                self.assertEqual(([r["tool_call_id"] for r in ancestor if r.get("role") == "tool"],
                                  any(summary in r.get("text", "") for r in current),
                                  any(summary in r.get("text", "") for r in ancestor)), (["original"], True, False))

    # RFC §5.1-28 — 同一个 assistant 声明两个工具时，从任意一个工具发起折叠都必须保留完整组的结果。
    # RFC §5.2-61 — 折叠回挂保留祖先。原工具组在历史叶上仍可完整读回，WAL 通过 fsck。
    # RFC §8.1-13 — 自动摘要也是 Canonical IR，工具调用及结果须全部闭合，折叠后的普通窗口不再含原工具组。
    def test_fold_preserves_complete_tool_groups_in_summary_and_history(self):
        self.mask_contract_hook()
        self.script({"shell": "/bin/sh"})
        self.success("-q", "-c", self.wal, "--no-compact", args=("origin",))
        prefix = self.wal.read_bytes()
        origin, = [r for r in self.records(self.wal) if r.get("role") == "user"]
        replies = self.root / "responses.json"
        summary = "组内折叠摘要"
        for auto in (False, True):
            for order in (("fold-trigger", "companion"), ("companion", "fold-trigger")):
                with self.subTest(auto=auto, order=order):
                    self.wal.write_bytes(prefix)
                    fold_cmd = aclr_command("-t", str(origin["turn_id"]), *([] if auto else [summary]))
                    commands = {"fold-trigger": fold_cmd, "companion": "printf companion-output"}
                    group = [tool_frames(commands[name], name)[0] for name in order]
                    group.append({"type": "done", "finish_reason": "tool_calls"})
                    frames = [group] + ([text_frames(summary)] if auto else []) + [text_frames("after group")]
                    replies.write_text(json.dumps(frames))
                    result = self.invoke("-q", "-c", self.wal, "--no-compact", args=("fold this group",))
                    requests = self.records(self.calls)
                    wire_groups = [([c["id"] for message in call["ir"] for c in message.get("tool_calls", [])],
                                    [r["tool_call_id"] for r in call["ir"] if r.get("role") == "tool"])
                                   for call in requests]
                    nodes = self.records(self.wal)
                    group_results = [r for r in nodes if r.get("role") == "tool"]
                    folds = [(r["from_turn"], r["to_turn"], r["parent_id"], r["summary"])
                             for r in nodes if r["type"] == "fold"]
                    events = self.records(self.trace)
                    ended = [row["tool_call_id"] for row in events if row["type"] == "tool_end"]
                    completed_fold = [(origin["turn_id"], group_results[-1]["turn_id"], origin["parent_id"], summary)]
                    checked = subprocess.run([self.binary, "fsck", self.wal], cwd=self.root, env=self.env,
                                             capture_output=True, timeout=6)
                    prefix_intact = self.wal.read_bytes().startswith(prefix)
                    replies.unlink()
                    replay = self.invoke("-q", "-c", self.wal, "--no-compact", "--leaf", str(group_results[-1]["id"]),
                                         args=("replay original group",))
                    old_ir = self.records(self.calls)[0]["ir"] if self.calls.exists() else []
                    old_results = [r["tool_call_id"] for r in old_ir if r.get("role") == "tool"]
                    no_tools = ([], [])
                    expected_wire = [no_tools] + ([(list(order), list(order))] if auto else []) + [no_tools]
                    with self.subTest(surface="canonical IR"):
                        # RFC-ASSERT §8.1-13
                        self.assertEqual((tool_names(requests), wire_groups,
                                          any(summary in row.get("text", "") for row in requests[-1]["ir"])),
                                         ([["shell"], [], ["shell"]] if auto else [["shell"], ["shell"]],
                                          expected_wire, True), result.stderr)
                    with self.subTest(surface="WAL and replay"):
                        # RFC-ASSERT §5.1-28, §5.2-61
                        self.assertEqual((result.returncode, result.stdout, ended,
                                          [row["tool_call_id"] for row in group_results], prefix_intact, folds,
                                          checked.returncode, replay.returncode, old_results),
                                         (0, b"after group", list(order), list(order), True, completed_fold,
                                          0, 0, list(order)), (result.stderr, checked.stderr, replay.stderr))

    # RFC §5.1-29 — 同一命令含合法 fold 及越界 fold，分别颠倒顺序。越界范围只形成错误反馈，合法折叠仍正确回挂。
    # RFC §6.2-17 — 两行真实控制帧各自解析。一次工具调用只提交其中唯一合法的摘要且不调用自动摘要 Provider。
    def test_invalid_fold_frame_does_not_replace_a_valid_neighbor(self):
        self.mask_contract_hook()
        self.script({"shell": "/bin/sh"})
        self.success("-q", "-c", self.wal, "--no-compact", args=("origin",))
        prefix = self.wal.read_bytes()
        origin, = [row for row in self.records(self.wal) if row.get("role") == "user"]
        approved = aclr_command("-t", str(origin["turn_id"]), "kept summary")
        replies = self.root / "responses.json"
        for invalid in (0, 2**64 - 1):
            frame = json.dumps({"op": "fold", "from_turn": invalid, "summary": "excluded summary"})
            rejected = "printf '%s\\n' " + shlex.quote(frame) + ' > "$ANIX_CTL"'
            for commands in ((approved, rejected), (rejected, approved)):
                with self.subTest(invalid=invalid, invalid_first=commands[0] == rejected):
                    self.wal.write_bytes(prefix)
                    replies.write_text(json.dumps([tool_frames("; ".join(commands), "two-frames"),
                                                  text_frames("continued after fold")]))
                    result = self.success("-q", "-c", self.wal, "--no-compact", args=("two fold frames",))
                    nodes = self.records(self.wal)
                    applied = [(r["from_turn"], r["parent_id"], r["summary"]) for r in nodes if r["type"] == "fold"]
                    logged = [r["summary"] for r in self.records(self.trace) if r["type"] == "fold"]
                    # RFC-ASSERT §6.2-17
                    self.assertEqual((tool_names(self.records(self.calls)), logged, result.stdout),
                                     ([["shell"], ["shell"]], ["kept summary"], b"continued after fold"))
                    tool, = [row for row in nodes if row.get("tool_call_id") == "two-frames"]
                    # RFC-ASSERT §5.1-29
                    self.assertEqual((tool["is_error"], f"turn_id {invalid}" in tool["text"], applied,
                                      self.wal.read_bytes().startswith(prefix)),
                                     (True, True, [(origin["turn_id"], origin["parent_id"], "kept summary")], True))

    # RFC §6.2-20 — #40 原始输入为 t3/first 与 t1/second。分别单发、合发与反序合发，在真实 CTL 写端旁留存同一份字节。
    # RFC §5.1-32 — 单发时 t3 切到发起工具调用的 t2，t1 切到首个用户节点；对每个实际落盘的摘要检查对齐点和父节点。
    # RFC §8.4-40 — 对照本轮 WAL 逐条核对 fold 事件；Trace 如给出节点或父节点 ID，应能回指对应记录。
    # RFC §5.2-66 — 用活跃父链推导冻结前缀、用户原文与可见摘要，再把下一次模型请求同独立进程的重放逐条比较。
    def test_two_valid_fold_frames_in_one_tool_agree_with_trace_and_replayed_history(self):
        self.mask_contract_hook()
        self.script({"shell": "/bin/sh"}, prompt="frozen prefix")
        summaries = {3: "first", 1: "second"}
        responses = self.root / "responses.json"
        observations = {}
        for turns in ((3,), (1,), (3, 1), (1, 3)):
            with self.subTest(turns=turns):
                label = "-".join(map(str, turns))
                wal = self.root / (label + ".wal")
                submitted = self.root / (label + ".jsonl")
                frames = [json.dumps({"op": "fold", "from_turn": t, "summary": summaries[t]}) for t in turns]
                cmd = "printf '%s\\n' " + shlex.join(frames) + ' | tee ' + shlex.quote(str(submitted)) + ' > "$ANIX_CTL"'
                responses.write_text(json.dumps([tool_frames(cmd, "publish-folds"), text_frames("after folds")]))
                result = self.invoke("-q", "-c", wal, "--no-compact", args=("origin",))
                # RFC-ASSERT §6.2-20
                self.assertEqual(submitted.read_bytes(), ("\n".join(frames) + "\n").encode())
                rows = self.records(wal)
                user, = [r for r in rows if r.get("role") == "user"]
                call, = [r for r in rows if r.get("tool_calls")]
                folds = [r for r in rows if r["type"] == "fold"]
                recorded = [r["summary"] for r in folds]
                expected = {"first": (2, call["parent_id"]), "second": (1, user["parent_id"])}
                # The RFC specifies each committed fold. #40 separately asks how two valid frames
                # are resolved. Keep the submitted order and the committed order as distinct evidence.
                # RFC-ASSERT §5.1-32
                self.assertEqual([(r["from_turn"], r["parent_id"]) for r in folds], [expected[s] for s in recorded])
                self.assertEqual(len(recorded), len(set(recorded)))
                self.assertTrue(set(recorded) <= {summaries[t] for t in turns})
                if len(turns) == 1:
                    # RFC-ASSERT §5.1-32
                    self.assertEqual((result.returncode, recorded), (0, [summaries[turns[0]]]), result.stderr)
                trace = self.records(self.trace)
                events = [e for e in trace if e["type"] == "fold"]
                # RFC-ASSERT §8.4-40
                self.assertEqual([(e.get("node_id", r["id"]), e.get("parent_id", r["parent_id"]))
                                  for e, r in zip(events, folds, strict=True)],
                                 [(r["id"], r["parent_id"]) for r in folds])
                checked = subprocess.run([self.binary, "fsck", wal], env=self.env, capture_output=True, timeout=5)
                self.assertEqual(checked.returncode, 0, checked.stderr)
                observations[turns] = (recorded, result.returncode)
                if result.returncode:
                    self.assertTrue(result.stderr or any(e["type"] == "error" for e in trace))
                    continue
                self.assertEqual(result.stdout, b"after folds")
                tool, = [r for r in rows if r.get("tool_call_id") == "publish-folds"]
                self.assertEqual((user["turn_id"], call["turn_id"], tool["turn_id"]), (1, 2, 3))
                live = self.records(self.calls)[-1]["ir"][1:]
                final = rows[-1]
                self.assertEqual((final["role"], final["text"]), ("assistant", "after folds"))
                by_id = {r["id"]: r for r in rows}
                lineage = []
                node = final
                while "parent_id" in node:
                    self.assertLess(node["parent_id"], node["id"])
                    node = by_id[node["parent_id"]]
                    lineage.append(node)
                active = [r["summary"] for r in reversed(lineage) if r["type"] == "fold"]
                users = [m["text"] for m in live if m["role"] == "user"]
                # RFC-ASSERT §5.2-66
                self.assertEqual(([m["text"] for m in live if m["role"] == "system"], "origin" in users,
                                  [s for text in users for s in summaries.values() if s in text]),
                                 (["frozen prefix"], user in lineage, active))
                responses.unlink()
                self.success("-q", "-c", wal, "--no-compact", args=("replay",))
                replay = self.records(self.calls)[0]["ir"][1:]
                # RFC-ASSERT §5.2-66
                self.assertEqual((replay[:-2], [m["text"] for m in replay[-2:]]), (live, ["after folds", "replay"]))
        if (3, 1) in observations:
            matched = observations[(3, 1)] == (["first", "second"], 0)
            verdict = "已满足" if matched else "未满足"
            outcomes = ["→".join(map(str, turns)) + f" 实写 {','.join(recorded) or '无'}（退出 {code}）"
                        for turns, (recorded, code) in observations.items()]
            self.issue_observations = {40: f"{verdict}原单要求的 3→1 依次落盘 first、second。 " + "。 ".join(outcomes)}
            print("fold frames #40 " + self.issue_observations[40], flush=True)

    # RFC §6.2-22 — 外部工具向同一 CTL 入口写省略、JSON null、空串、纯空白和非空字符串；区分实际调用压缩器与手工透传。
    # RFC §5.1-33 — 计数由独立压缩器写下。每次自动折叠只调用一次并保存返回值，手工折叠逐字符保存输入。
    def test_fold_summary_wire_values_match_compactor_calls_and_committed_text(self):
        self.mask_contract_hook()
        self.script({"shell": "/bin/sh"}, prompt="frozen summary test")
        compactor = self.root / "summarize"
        compactor.write_text("#!/bin/sh\ncat > compact-input\nprintf 'called\\n' >> compact-calls\nprintf computed\n")
        compactor.chmod(0o700)
        self.configure(extra=f'[compact]\nbin="{compactor}"')
        responses = self.root / "responses.json"
        responses.write_text(json.dumps([tool_frames('cat control.jsonl > "$ANIX_CTL"', "publish-summary"),
                                         text_frames("continued")]))
        compact_input, count = self.root / "compact-input", self.root / "compact-calls"
        computed = "computed"
        outcomes = []
        cases = (("省略", {}), ("JSON null", {"summary": None}), ("空串", {"summary": ""}),
                 ("两个空格", {"summary": "  "}), ("Unicode 空白", {"summary": "\t\u3000"}),
                 ("文本 null", {"summary": "null"}), ("有首尾空白的正文", {"summary": "  雪\n尾\t"}))
        for index, (label, fields) in enumerate(cases):
            with self.subTest(label=label):
                compact_input.unlink(missing_ok=True)
                count.unlink(missing_ok=True)
                wal = self.root / f"summary-{index}.wal"
                frame = {"op": "fold", "from_turn": 1, **fields}
                (self.root / "control.jsonl").write_bytes((json.dumps(frame, ensure_ascii=False) + "\n").encode())
                result = self.invoke("-q", "-c", wal, "--no-compact", args=("original",))
                nodes = self.records(wal)
                summaries = [r["summary"] for r in nodes if r["type"] == "fold"]
                calls = count.read_bytes().splitlines() if count.exists() else []
                value = fields.get("summary")
                if calls:
                    subwindow = self.records(compact_input)
                    # RFC-ASSERT §5.1-33
                    self.assertEqual((calls, subwindow[0]["tools"], any(m.get("text") == "original" for m in subwindow),
                                      summaries), ([b"called"], [], True, [computed]))
                    outcome = "自动摘要"
                elif summaries:
                    self.assertIsInstance(value, str)
                    # RFC-ASSERT §5.1-33
                    self.assertEqual((compact_input.exists(), summaries), (False, [value]))
                    outcome = "手工摘要"
                else:
                    self.assertFalse(compact_input.exists())
                    outcome = "未写 fold"
                # Empty, whitespace and JSON null are the unresolved inputs in #41. The two
                # documented paths still have a unique expected outcome on every platform.
                if not fields or (isinstance(value, str) and value.strip()):
                    # RFC-ASSERT §6.2-22
                    self.assertEqual((result.returncode, result.stdout, outcome),
                                     (0, b"continued", "手工摘要" if fields else "自动摘要"), result.stderr)
                trace = [e for e in self.records(self.trace) if e["type"] == "fold"]
                self.assertEqual(len(trace), len(summaries))
                tools = [r for r in nodes if r.get("tool_call_id") == "publish-summary"]
                self.assertLessEqual(len(tools), 1)
                tool_state = "无工具结果"
                if tools:
                    tool_state = "工具错误" if tools[0].get("is_error", False) else "工具成功"
                if result.returncode == 0:
                    live = self.records(self.calls)[-1]["ir"]
                    self.assertEqual([m["text"] for m in live if m.get("role") == "system"], ["frozen summary test"])
                    user_messages = [m["text"] for m in live if m.get("role") == "user"]
                    self.assertEqual("original" in user_messages, not summaries)
                    if summaries:
                        self.assertTrue(any(summaries[0] in t for t in user_messages), (summaries, user_messages))
                outcomes.append(f"{label} {outcome}（{tool_state}，退出 {result.returncode}）")
        self.issue_observations = {41: "Core 原始 JSONL。 " + "。 ".join(outcomes)}
        print(self.issue_observations[41], flush=True)

    # RFC §5.1-11 — 第二次折叠包含第一次摘要及其已折叠用量。五个字段按独立账目相加且不会重复累计。
    # RFC §5.2-28 — 同一 WAL 选择最新、第一次折叠或原始叶子后，各自恢复正确摘要与分支用量。
    # RFC §8.2-13 — 真实嵌套自动/手工折叠前后的 Provider 用量按包含式五字段原样聚合。
    def test_nested_aclr_folds_preserve_usage_once_per_selected_branch(self):
        self.script({"shell": "/bin/sh"})
        responses = self.root / "responses.json"
        keep = metered(22, 5, 3, 1, 2)
        tail = metered(38, 9, 6, 3, 4)
        tool_one = metered(51, 11, 8, 7, 2)
        summary_usage = metered(66, 13, 12, 2, 7)
        after_one = metered(70, 8, 10, 4, 5)
        tool_two = metered(88, 17, 9, 8, 2)
        after_two = metered(90, 18, 11, 6, 6)
        for text, usage in [("kept origin", keep), ("unfolded tail", tail)]:
            responses.write_text(json.dumps([text_frames(text, usage=usage)]))
            self.success("-q", "-c", self.wal, "--no-compact", args=(text,))
        original = self.records(self.wal)
        ancestor = original[-1]["id"]
        turn = next(row["turn_id"] for row in original if row.get("role") == "user" and row["text"] == "unfolded tail")
        cmd = aclr_command("-t", str(turn))
        responses.write_text(json.dumps([
            tool_frames(cmd, "fold-one", usage=tool_one), text_frames("摘要一", usage=summary_usage),
            text_frames("after one", usage=after_one),
        ]))
        self.success("-q", "-c", self.wal, "--no-compact", args=("first fold",))
        first = self.records(self.wal)
        first_leaf = first[-1]["id"]
        expected_first = sum_usage(keep, tail, tool_one, summary_usage, after_one)
        first_end, = [e for e in self.records(self.trace) if e["type"] == "run_end"]
        cmd = aclr_command("-t", str(turn), "手工摘要二")
        responses.write_text(json.dumps([tool_frames(cmd, "fold-two", usage=tool_two),
                                         text_frames("after two", usage=after_two)]))
        self.success("-q", "-c", self.wal, "--no-compact", args=("second fold",))
        one, two = [row for row in self.records(self.wal) if row["type"] == "fold"]
        expected_last = sum_usage(expected_first, tool_two, after_two)
        second_end, = [e for e in self.records(self.trace) if e["type"] == "run_end"]
        # RFC-ASSERT §5.1-11, §8.2-13
        self.assertEqual((one["fold_usage"], one["pruned_usage"], two.get("fold_usage"), two["pruned_usage"],
                          first_end["session_usage"], second_end["session_usage"]),
                         (summary_usage, sum_usage(tail, tool_one), None,
                          sum_usage(tail, tool_one, summary_usage, after_one, tool_two), expected_first, expected_last))
        responses.unlink()
        for leaf, expected, summary_marker in [(None, expected_last, "手工摘要二"),
                                               (first_leaf, expected_first, "摘要一"),
                                               (ancestor, sum_usage(keep, tail), "unfolded tail")]:
            with self.subTest(leaf=leaf):
                options = [] if leaf is None else ["--leaf", str(leaf)]
                self.success("-q", "-c", self.wal, "--no-compact", *options, args=("replay",))
                start, = [e for e in self.records(self.trace) if e["type"] == "run_start"]
                users = [row["text"] for row in self.records(self.calls)[0]["ir"] if row.get("role") == "user"]
                markers = ("手工摘要二", "摘要一", "unfolded tail")
                # RFC-ASSERT §5.2-28
                self.assertEqual((start["session_usage"], users[0], users[-1],
                                  [marker for marker in markers if any(marker in text for text in users)]),
                                 (expected, "kept origin", "replay", [summary_marker]))

    # RFC §5.1-12 — 自动折叠优先调用真正的外部压缩器，传入对齐后的完整工具对与无工具能力的 IR。
    # RFC §5.2-29 — 若外部压缩器没有产生可用摘要，历史保持可重放，不追加虚假 fold 节点。
    def test_aclr_external_compactor_receives_the_tail_and_must_return_a_summary(self):
        self.script({"shell": "/bin/sh"}, prompt="distinct frozen prefix")
        compact = self.root / "summarize"
        self.configure(extra=f'[compact]\nbin="{compact}"\nprovider="second"')
        input_log = self.root / "compact-input"
        cases = [("success", "printf '  外部结果  \\n'"), ("empty", "printf ' \\t\\n'"),
                 ("error", "printf 'fixture failed' >&2; exit 7"), ("invalid-utf8", "printf '\\377'")]
        responses = self.root / "responses.json"
        for name, body in cases:
            with self.subTest(compactor=name):
                compact.write_text(f"#!/bin/sh\ncat > compact-input\n{body}\n")
                compact.chmod(0o700)
                self.wal.unlink(missing_ok=True)
                responses.write_text(json.dumps([
                    tool_frames("printf preserved-tool-output", "selected"), text_frames("original tail"),
                ]))
                self.success("-q", "-c", self.wal, "--no-compact", args=("kept user",))
                prefix = self.wal.read_bytes()
                old = self.records(self.wal)
                original_tool, = [r for r in old if r.get("role") == "tool"]
                aligned_start, = [r["turn_id"] for r in old if r.get("tool_calls")]
                command = aclr_command("-t", str(original_tool["turn_id"]))
                responses.write_text(json.dumps([tool_frames(command, "aclr-tail"), text_frames("continued")]))
                input_log.unlink(missing_ok=True)
                run = self.success("-q", "-c", self.wal, "--no-compact", args=("fold request",))
                calls = self.records(self.calls)
                nodes = self.records(self.wal)
                captured = self.records(input_log)
                candidate, = [r for r in nodes if r.get("tool_call_id") == "aclr-tail"]
                expected_messages = [(r["role"], r["turn_id"]) for r in nodes if r.get("role")
                                     and aligned_start <= r["turn_id"] <= candidate["turn_id"]]
                observed_messages = [(row["role"], row["turn_id"]) for row in captured[1:] if row["role"] != "system"]
                # RFC-ASSERT §5.1-12
                self.assertEqual((captured[0]["tools"], observed_messages,
                                  [row["tool_call_id"] for row in captured[1:] if row["role"] == "tool"],
                                  any("distinct frozen prefix" in row.get("text", "") for row in captured),
                                  [call["provider_bin"] for call in calls]),
                                 ([], expected_messages, ["selected", "aclr-tail"], False, ["first", "first"]))
                folded = [r["summary"] for r in nodes if r["type"] == "fold"]
                provider_sees_original = any("preserved-tool-output" in r.get("text", "")
                                             for r in calls[-1]["ir"] if r.get("role") == "tool")
                # RFC-ASSERT §5.2-29
                self.assertEqual((folded, provider_sees_original, bool(candidate.get("is_error")), run.stdout,
                                  self.wal.read_bytes().startswith(prefix)),
                                 (["外部结果"], False, False, b"continued", True) if name == "success"
                                 else ([], True, True, b"continued", True))

    # RFC §5.1-34 — #42 的第一轮工具直接发布 t1 的无摘要帧。相同历史分别交给外部程序与内置摘要 Provider，核对实际路由和 fold。
    # RFC §8.1-16 — 在两个压缩入口读取完整 JSONL，检查头部、t1 用户、t2 调用、t3 结果的原文、顺序与关联 ID；额外指令另作观察。
    def test_first_tail_fold_records_the_instruction_actually_sent_to_each_compactor(self):
        self.mask_contract_hook()
        self.script({"shell": "/bin/sh"}, prompt="frozen prefix outside the tail")
        command = 'cat control.jsonl > "$ANIX_CTL"'
        (self.root / "control.jsonl").write_text('{"op":"fold","from_turn":1}\n')
        replies = self.root / "responses.json"
        compact_input = self.root / "compact-input"
        measured = []
        for backend in ("external", "provider"):
            with self.subTest(backend=backend):
                compact_input.unlink(missing_ok=True)
                if backend == "external":
                    self.use_external_compactor("computed")
                else:
                    self.configure(extra='[compact]\nprovider="second"')
                responses = [tool_frames(command, "publish"), text_frames("normal answer")]
                if backend == "provider":
                    responses.insert(1, text_frames("computed"))
                replies.write_text(json.dumps(responses))
                wal = self.root / (backend + ".wal")
                result = self.success("-q", "-c", wal, "--no-compact", args=("start tail",))
                requests = self.records(self.calls)
                folds = [(r["from_turn"], r["summary"]) for r in self.records(wal) if r["type"] == "fold"]
                # RFC-ASSERT §5.1-34
                self.assertEqual(([c["provider_bin"] for c in requests], compact_input.exists(), folds, result.stdout),
                                 (["first", "first"] if backend == "external" else ["first", "second", "first"],
                                  backend == "external", [(1, "computed")], b"normal answer"))
                final_messages = requests[-1]["ir"][1:]
                # RFC-ASSERT §5.1-34
                self.assertEqual(([m["text"] for m in final_messages if m["role"] == "system"],
                                  [m["role"] for m in final_messages], "computed" in final_messages[-1]["text"]),
                                 (["frozen prefix outside the tail"], ["system", "user"], True))
                ir = self.records(compact_input) if backend == "external" else requests[1]["ir"]
                header, messages = ir[0], ir[1:]
                expected_header = {"ir_version": 1, "type": "header", "tools": [],
                                   "meta": {"stderr_mode": "explicit", "cwd": str(self.root)}}
                expected_tail = [
                    {"role": "user", "turn_id": 1, "text": "start tail"},
                    {"role": "assistant", "turn_id": 2,
                     "tool_calls": [{"id": "publish", "name": "shell", "arguments": {"cmd": command}}]},
                    {"role": "tool", "turn_id": 3, "tool_call_id": "publish", "text": "[t3] exit=0\n"},
                ]
                ids = {(m["role"], m["turn_id"]) for m in expected_tail}
                original = [m for m in messages if (m["role"], m["turn_id"]) in ids]
                extra = [m for m in messages if (m["role"], m["turn_id"]) not in ids]
                # Compare required values while permitting additional fields on a valid IR message.
                # The issue observation below also compares the entire header and history, so an
                # instruction added to an existing record will not be reported as an identical wire.
                # RFC-ASSERT §8.1-16
                self.assertEqual(({k: header[k] for k in ("type", "ir_version", "tools")},
                                  header["meta"]["stderr_mode"], header["meta"]["cwd"],
                                  [{k: actual.get(k) for k in expected}
                                   for actual, expected in zip(original, expected_tail, strict=True)]),
                                 ({"type": "header", "ir_version": 1, "tools": []}, "explicit", str(self.root), expected_tail))
                self.assertNotIn("frozen prefix outside the tail", json.dumps(ir, ensure_ascii=False))
                identical = header == expected_header and original == expected_tail
                extras = "、".join(f'{m["role"]}(t{m["turn_id"]}) {m.get("text", "")[:100]}' for m in extra) or "无"
                label = "外部程序" if backend == "external" else "内置 Provider"
                measured.append(f"{label}收到的头及三条历史{'与本组输入一致' if identical else '含其他字段或值'}，额外消息 {extras}")
        self.issue_observations = {42: "。 ".join(measured)}
        print(self.issue_observations[42], flush=True)

    # RFC §5.1-13 — 真实 aclr 请求落在 checkpoint 以前或当前工具 turn 之后时，Core 拒绝产生 fold。
    # RFC §5.2-30 — 同一检查点后的首个合法 turn 可折叠；已冻结前缀和旧 WAL 字节保持原样。
    def test_aclr_fold_rejects_ranges_outside_the_current_checkpoint(self):
        self.script({"shell": "/bin/sh"}, prompt="frozen through checkpoint")
        responses = self.root / "responses.json"
        self.success("-q", "-c", self.wal, "--no-compact", args=("old history",))
        responses.write_text(json.dumps([
            tool_frames(aclr_command("-s"), "checkpoint"), text_frames("full summary"), text_frames("settled"),
        ]))
        self.success("-q", "-c", self.wal, "--no-compact", args=("request checkpoint",))
        checkpoint, = [row for row in self.records(self.wal) if row["type"] == "checkpoint"]
        prefix = self.wal.read_bytes()
        checkpoint_turn = checkpoint["turn_id"]
        frozen, = [r["text"] for r in self.records(self.calls)[-1]["ir"] if r.get("role") == "system"]
        for invalid in (checkpoint_turn, 2**64 - 1):
            with self.subTest(boundary=invalid):
                responses.write_text(json.dumps([
                    tool_frames(aclr_command("-t", str(invalid), "disallowed"), "invalid-range"),
                    text_frames("original branch still live"),
                ]))
                self.success("-q", "-c", self.wal, "--no-compact", args=("invalid range",))
                nodes = self.records(self.wal)
                calls = self.records(self.calls)
                tool = [r for r in calls[-1]["ir"] if r.get("tool_call_id") == "invalid-range"][-1]
                # RFC-ASSERT §5.1-13
                self.assertEqual((len(calls), bool(tool.get("is_error")), f"invalid aclr -t turn_id {invalid}" in tool["text"],
                                  any(r["type"] == "fold" for r in nodes),
                                  [r["text"] for r in calls[-1]["ir"] if r.get("role") == "system"],
                                  self.wal.read_bytes().startswith(prefix)),
                                 (2, True, True, False, [frozen], True))
        before_valid = self.wal.read_bytes()
        legal = checkpoint_turn + 1
        responses.write_text(json.dumps([
            tool_frames(aclr_command("-t", str(legal), "first legal"), "in-range"), text_frames("resumed"),
        ]))
        result = self.success("-q", "-c", self.wal, "--no-compact", args=("valid range",))
        fold, = [row for row in self.records(self.wal) if row["type"] == "fold"]
        final = self.records(self.calls)[-1]["ir"]
        # RFC-ASSERT §5.2-30
        self.assertEqual((fold["from_turn"], fold["summary"], self.wal.read_bytes().startswith(before_valid),
                          [r["text"] for r in final if r.get("role") == "system"], result.stdout),
                         (legal, "first legal", True, [frozen], b"resumed"))

    # RFC §5.1-05 — 指定外部摘要器后，首次自动压缩调用该程序一次；普通 Provider 只收到压缩后的窗口。
    # RFC §7.2-06 — 初次冻结与 checkpoint 重建均实际执行 pre-context.d，外部 hook 的两次输出可以区分。
    # RFC §5.2-13 — checkpoint 后仍可显式选择旧叶，在同一 WAL 中恢复压缩前的冻结提示。
    def test_external_compactor_refreshes_hook_and_precheckpoint_leaf_is_reusable(self):
        compact = self.root / "summarize"
        compact.write_text("#!/bin/sh\ncat > compact-input\nprintf 'external-summary'\n")
        compact.chmod(0o700)
        self.configure(extra=f'[compact]\nbin="{compact}"')
        hook = self.root / "hooks/pre-context.d/20-counter"
        hook.parent.mkdir(parents=True)
        hook.write_text(f"#!{sys.executable}\n" + '''
import json, sys
from pathlib import Path
counter = Path("counter")
n = 1 + (int(counter.read_text()) if counter.exists() else 0)
counter.write_text(str(n))
for line in sys.stdin.buffer:
    r = json.loads(line)
    if r.get("role") == "system":
        r["text"] += "|hook-" + str(n)
    print(json.dumps(r))
''')
        hook.chmod(0o700)
        self.success("-c", self.wal, "--no-compact", args=("historic",))
        old_leaf = self.records(self.wal)[-1]["id"]
        self.success("-c", self.wal, "--compact-threshold", "1", args=("new-input",))
        calls = self.records(self.calls)
        compact_input = self.records(self.root / "compact-input")
        end_ir = calls[-1]["ir"]
        # RFC-ASSERT §5.1-05
        self.assertEqual((len(calls), any(r.get("text") == "new-input" for r in compact_input),
                          any("external-summary" in r.get("text", "") for r in end_ir)), (1, True, True))
        # RFC-ASSERT §7.2-06
        self.assertEqual(([r["text"].endswith("|hook-2") for r in end_ir if r.get("role") == "system"],
                          (self.root / "counter").read_text()), ([True], "2"))
        self.success("-c", self.wal, "--leaf", str(old_leaf), "--no-compact", args=("old-branch",))
        old_ir = self.records(self.calls)[0]["ir"]
        # RFC-ASSERT §5.2-13
        self.assertEqual(([r["text"].endswith("|hook-1") for r in old_ir if r.get("role") == "system"],
                          any("external-summary" in r.get("text", "") for r in old_ir)), ([True], False))

    # RFC §5.1-06 — 上次有 usage 的存活 assistant 决定预算；较新的无计量回复不能清掉该基准。
    # RFC §5.1-07 — 在当前有较新 usage 或全无 usage 时重新计算。同一短输入只在有效水位超限时拒绝调度。
    def test_resumed_budget_uses_latest_metered_assistant_instead_of_last_record(self):
        self.mask_contract_hook()
        responses = self.root / "responses.json"
        for first, second, allowed in [(1400, None, False), (1400, 20, True),
                                        (20, 1400, False), (None, None, True)]:
            with self.subTest(first=first, second=second):
                self.wal.unlink(missing_ok=True)
                for label, usage in [("first", first), ("second", second)]:
                    frames = text_frames(label)
                    frames[1:2] = ([{"type": "usage", "input_tokens": usage - 5, "output_tokens": 5}]
                                   if usage is not None else [])
                    responses.write_text(json.dumps([frames]))
                    self.success("-c", self.wal, "--max-tokens", "3000", "--no-compact", args=(label,))
                assistants = [row for row in self.records(self.wal) if row.get("role") == "assistant"]
                self.assertEqual([row["text"] for row in assistants], ["first", "second"])
                responses.write_text(json.dumps([text_frames("budget accepted")]))
                result = self.invoke("-c", self.wal, "--max-tokens", "1024", "--no-compact", args=("third",))
                # RFC-ASSERT §5.1-06, §5.1-07
                self.assertEqual((result.returncode, self.calls.exists(), result.stdout),
                                 (0, True, b"budget accepted") if allowed else (124, False, b""), result.stderr)

    # RFC §5.1-22 — 超限的旧窗口先经外部摘要器重建。硬上限使用新水位，低于上限 1 token 或相等时照常推理，高于 1 token 时阻断普通 Provider。
    # RFC §5.4-02 — 压缩完成但新窗口仍超限时退出 124，已经提交的系统提示与摘要可由 WAL 读取。
    def test_hard_budget_rechecks_the_committed_checkpoint_before_dispatch(self):
        self.mask_contract_hook()
        summary = "字" * 1100
        self.use_external_compactor(summary)
        responses = self.root / "responses.json"
        responses.write_text(json.dumps([text_frames("old answer", usage={"input_tokens": 2290, "output_tokens": 10})]))
        self.script(prompt="original system")
        self.success("-q", "-c", self.wal, "--no-compact", args=("original question",))
        prefix = self.wal.read_bytes()
        self.script(prompt="refreshed system")
        responses.write_text(json.dumps([text_frames("checkpoint accepted")]))
        options = ("-q", "-c", self.wal, "--compact-threshold", "1")
        args = ("input that triggered compaction",)
        self.success(*options, "--max-tokens", "4096", args=args)
        compact, = [r for r in self.records(self.trace) if r["type"] == "compact"]
        measured = compact["context"]["tokens"]
        self.assertLessEqual(1025, measured)
        self.assertLess(measured + 1, 2300)

        compact_input = self.root / "compact-input"
        rebuilt = [("system", "refreshed system"), ("user", f"<checkpoint>\n{summary}\n</checkpoint>")]
        for cap in (measured - 1, measured, measured + 1):
            with self.subTest(cap=cap):
                self.wal.write_bytes(prefix)
                compact_input.unlink()
                result = self.invoke(*options, "--max-tokens", str(cap), args=args)
                compaction_input = [r["text"] for r in self.records(compact_input) if r.get("role") == "user"]
                events = self.records(self.trace)
                compact, = [r for r in events if r["type"] == "compact"]
                rows = self.records(self.wal)
                checkpoint, = [i for i, row in enumerate(rows) if row["type"] == "checkpoint"]
                new_window = [(r["role"], r["text"]) for r in rows[checkpoint + 1:]]
                calls = self.records(self.calls) if self.calls.exists() else []
                sent = [[(r["role"], r["text"]) for r in call["ir"][1:]] for call in calls]
                # RFC-ASSERT §5.1-22
                self.assertEqual((compaction_input, compact["context"]["tokens"], self.wal.read_bytes().startswith(prefix)),
                                 (["original question", args[0]], measured, True))
                expected = ((124, b"", [], rebuilt) if cap < measured else
                            (0, b"checkpoint accepted", [rebuilt], rebuilt + [("assistant", "checkpoint accepted")]))
                # RFC-ASSERT §5.1-22, §5.4-02
                self.assertEqual((result.returncode, result.stdout, sent, new_window), expected, result.stderr)

    # RFC §6.2-07 — 模型调用实际 aclr -s，通过 ANIX_CTL 请求压缩；下一轮先请求 tools=[] 摘要，再恢复带工具推理。
    # RFC §5.1-08 — ACLR 触发的压缩写真实 checkpoint，之后的 Provider 请求看到新摘要。
    # RFC §5.1-15 — aclr -s 由真实 Shell 发送全量压缩帧，内核提交 checkpoint 后才开始下一轮推理。
    # RFC §R5-08 — 核对参考 aclr -s 触发的分节 ID 和真正进入 Provider 的摘要。
    def test_aclr_control_frame_commits_checkpoint_before_next_inference(self):
        self.script({"shell": "/bin/sh"})
        (self.root / "responses.json").write_text(json.dumps([
            tool_frames(aclr_command("-s"), "request-compact"),
            text_frames("compact summary"),
            text_frames("normal answer"),
        ]))
        result = self.success("-c", self.wal, "--no-compact")
        calls = self.records(self.calls)
        # RFC-ASSERT §6.2-07
        self.assertEqual(([[tool["name"] for tool in call["ir"][0]["tools"]] for call in calls], result.stdout),
                         ([["shell"], [], ["shell"]], b"normal answer"))
        checkpoint, = [row for row in self.records(self.wal) if row["type"] == "checkpoint"]
        compact, = [row for row in self.records(self.trace) if row["type"] == "compact"]
        text = [row.get("text", "") for row in calls[-1]["ir"][1:]]
        # RFC-ASSERT §5.1-08, §5.1-15, §R5-08
        self.assertEqual(("compact summary" in "\n".join(text), compact.get("checkpoint_node_id")),
                         (True, checkpoint["id"]))
