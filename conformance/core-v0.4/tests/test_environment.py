"""Exercise the RFC configuration environment through real process entry points."""
import subprocess
import time

from offline_app import OfflineApp


class Environment(OfflineApp):
    # RFC §3.4-10 — 六项配置分别从四个来源取得不同值，核对 Provider header、Trace 水位以及实际 stdout、stderr。
    def test_engine_environment_sits_between_cli_and_frontmatter(self):
        original = self.config.read_text()
        self.config.write_text(original.replace('shell="none"\n', 'shell="none"\noutput="reply"\nstderr="auto"\n'
                                                                  'max_turns=4\nmax_tokens=1800\nmax_output_tokens=400\n'))
        fields = {"shell": "/bin/sh", "output": "none", "stderr": "explicit",
                  "max_turns": 8, "max_tokens": 2200, "max_output_tokens": 600}
        env = {"ANIX_SHELL": "none", "ANIX_OUTPUT": "reply", "ANIX_STDERR": "auto",
               "ANIX_MAX_TURNS": "11", "ANIX_MAX_TOKENS": "3100", "ANIX_MAX_OUTPUT_TOKENS": "800"}
        cli = ["--shell", "/bin/sh", "--output", "none", "--stderr", "explicit",
               "--max-turns", "13", "--max-tokens", "4000", "--max-output-tokens", "900"]
        layers = [
            ("config", None, {}, [], ([], "reply", "auto", 4, 1800, 400, b"answer", True)),
            ("frontmatter", fields, {}, [], (["shell"], "none", "explicit", 8, 2200, 600, b"", False)),
            ("environment", fields, env, [], ([], "reply", "auto", 11, 3100, 800, b"answer", True)),
            ("cli", fields, env, cli, (["shell"], "none", "explicit", 13, 4000, 900, b"", False)),
        ]
        for layer, frontmatter, environment, options, expected in layers:
            with self.subTest(layer=layer):
                self.script(frontmatter)
                self.env.update(environment)
                result = self.success(*options)
                header = self.header()
                end, = [row for row in self.records(self.trace) if row["type"] == "run_end"]
                meta = header["meta"]
                # RFC-ASSERT §3.4-10
                self.assertEqual(([tool["name"] for tool in header["tools"]], meta["output_mode"], meta["stderr_mode"],
                                  meta["turn_budget"], end["context"]["max_tokens"], header["max_output_tokens"],
                                  result.stdout, b"[usage]" in result.stderr), expected)

    # RFC §3.4-11 — 同一输入在三种来源下交替启停自动压缩。摘要请求 tools 为空，普通推理有 shell。
    # RFC §3.1-16 — CLI --compact-threshold 和 --no-compact 覆盖脚本及环境，改变真实摘要调用次数。
    def test_compact_threshold_environment_can_be_overridden_at_cli(self):
        self.mask_contract_hook()
        self.script({"shell": "/bin/sh", "max_tokens": 1024, "compact_threshold": 0})
        for setting, options, expected in [(None, [], [["shell"]]), ("256", [], [[], ["shell"]]),
                                           ("256", ["--compact-threshold", "512"], [["shell"]]),
                                           ("256", ["--no-compact"], [["shell"]])]:
            with self.subTest(setting=setting, options=options):
                if setting is not None:
                    self.env["ANIX_COMPACT_THRESHOLD"] = setting
                self.success(*options, args=("x" * 950,))
                tools = [[tool["name"] for tool in call["ir"][0]["tools"]] for call in self.records(self.calls)]
                # RFC-ASSERT §3.4-11, §3.1-16
                self.assertEqual(tools, expected)

    # RFC §3.4-12 — 环境中的非法枚举值、不可执行 shell、越界数值在 WAL 打开与 Provider 启动前返回 2。
    def test_selected_environment_errors_stop_before_any_persistent_work(self):
        cases = {"ANIX_OUTPUT": "neither", "ANIX_STDERR": "verbose", "ANIX_SHELL": "./missing-shell",
                 "ANIX_MAX_TURNS": "0", "ANIX_MAX_TOKENS": "1023", "ANIX_MAX_OUTPUT_TOKENS": str(2**32),
                 "ANIX_COMPACT_THRESHOLD": "not-a-threshold", "ANIX_IDLE_TIMEOUT": "-1"}
        for variable, value in cases.items():
            with self.subTest(variable=variable, value=value):
                self.env[variable] = value
                try:
                    result = self.invoke("-c", self.wal)
                finally:
                    del self.env[variable]
                # RFC-ASSERT §3.4-12
                self.assertEqual((result.returncode, bool(result.stderr), self.wal.exists(), self.calls.exists()),
                                 (2, True, False, False), result.stderr)

    # RFC §3.4-13 — 在两轮历史之后指定 ANIX_LEAF，观察实际发送的历史及新 WAL 用户节点的 parent_id。
    # RFC §3.4-14 — 同时给环境与 --leaf 不同的合法叶，显式 CLI 选择应用自己的分支。
    def test_leaf_environment_selects_a_lineage_and_yields_to_cli(self):
        self.success("-c", self.wal, args=("common",))
        first_leaf = self.records(self.wal)[-1]["id"]
        self.success("-c", self.wal, args=("other branch",))
        second_leaf = self.records(self.wal)[-1]["id"]
        seed = self.wal.read_bytes()
        self.env["ANIX_LEAF"] = str(first_leaf)
        self.success("-c", self.wal, "--leaf", str(second_leaf), args=("cli selection",))
        users = [row["text"] for row in self.records(self.calls)[0]["ir"] if row.get("role") == "user"]
        new_user = self.records(self.wal)[-2]
        # RFC-ASSERT §3.4-14
        self.assertEqual((users, new_user["parent_id"]), (["common", "other branch", "cli selection"], second_leaf))

        self.wal.write_bytes(seed)
        self.success("-c", self.wal, args=("env selection",))
        users = [row["text"] for row in self.records(self.calls)[0]["ir"] if row.get("role") == "user"]
        new_user = self.records(self.wal)[-2]
        # RFC-ASSERT §3.4-13
        self.assertEqual((users, new_user["parent_id"]), (["common", "env selection"], first_leaf))

    # RFC §3.4-15 — 非法数字、零、不存在的节点，以及不带 WAL 的选择全部返回 2。每次使用相同 WAL 快照。
    def test_invalid_environment_leaf_is_rejected_before_dispatch(self):
        self.success("-c", self.wal)
        seed = self.wal.read_bytes()
        last_id = self.records(self.wal)[-1]["id"]
        for value, options in [("zero", ["-c", self.wal]), ("0", ["-c", self.wal]),
                               (str(last_id + 1), ["-c", self.wal]), (str(last_id), [])]:
            with self.subTest(value=value, options=options):
                self.wal.write_bytes(seed)
                self.env["ANIX_LEAF"] = value
                result = self.invoke(*options)
                # RFC-ASSERT §3.4-15
                self.assertEqual((result.returncode, bool(result.stderr), self.calls.exists(), self.wal.read_bytes() == seed),
                                 (2, True, False, True), result.stderr)

    # RFC §3.4-16 — 空队列按 ANIX_IDLE_TIMEOUT 退出。CLI 有效值应覆盖不能解析的环境值。
    # RFC §3.1-20 — 明确指定 --idle-timeout 1 时，空队列达到限制后才退出。
    def test_idle_timeout_environment_closes_empty_inbox_unless_cli_overrides(self):
        for value, options in [("1", []), ("invalid", ["--idle-timeout", "1"])]:
            with self.subTest(value=value):
                self.env["ANIX_IDLE_TIMEOUT"] = value
                before = time.monotonic()
                result = self.success("--inbox", self.root / "empty", *options, args=())
                events = self.records(self.trace)
                # RFC-ASSERT §3.4-16, §3.1-20
                self.assertEqual((time.monotonic() - before >= 1, result.stdout,
                                  any(event["type"] == "idle" for event in events), self.calls.exists()),
                                 (True, b"", True, False))

    # RFC §4.1-03 — 通过环境选可写 fd 3；CLI 切换至 fd 4；拒绝不可写读端及低编号。
    # RFC §3.4-17 — 同时提供两个真实可写描述符，只有优先级较高的通道收到 Trace。
    # RFC §3.1-18 — CLI --trace-fd 选择实际写端，环境指定的写端保留为空。
    def test_trace_descriptor_environment_and_cli_use_separate_streams(self):
        route = 'exec "$@" 3>env-trace 4>cli-trace 5</dev/null'
        for value, options, written, code in [("3", [], "env-trace", 0),
                                               ("3", ["--trace-fd=4"], "cli-trace", 0),
                                               ("3", ["--trace-fd", "4"], "cli-trace", 0),
                                               ("5", [], None, 2), ("2", [], None, 2)]:
            with self.subTest(value=value, options=options):
                self.env["ANIX_TRACE_FD"] = value
                argv = ["/bin/sh", "-c", route, "fixture", self.binary, "-q", *options,
                        self.agent, "--", "answer now"]
                result = subprocess.run(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                        capture_output=True, timeout=8)
                seen = {name: [row["type"] for row in self.records(self.root / name)]
                        for name in ("env-trace", "cli-trace")}
                # RFC-ASSERT §4.1-03, §3.4-17, §3.1-18
                self.assertEqual((result.returncode, {name for name, events in seen.items() if events}),
                                 (code, {written} if written else set()), result.stderr)
                if written:
                    # RFC-ASSERT §4.1-03
                    self.assertEqual((seen[written][0], seen[written][-1], result.stdout),
                                     ("run_start", "run_end", b"answer"))
