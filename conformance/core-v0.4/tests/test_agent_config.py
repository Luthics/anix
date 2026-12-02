"""Frontmatter, configuration and field boundaries through public CLI, Trace, IR and WAL."""
from itertools import product

from offline_app import OfflineApp


class AgentConfig(OfflineApp):
    # RFC §3.2-01 — 对 LF、CRLF 分别输入中文、内部空行和缩进，冻结 system 提示保留正文。
    # RFC §3.2-02 — 仅移除首行 shebang；正文中的 #! 和 --- 作为文字保留，首尾空行被裁掉。
    # RFC §3.2-03 — x-* 扩展的嵌套值不进入提示词，缺失 frontmatter 时全文仍可用作提示词。
    def test_prompt_boundary_and_line_endings_reach_the_provider(self):
        self.mask_contract_hook()
        body = "  保留缩进\n\n#!inside\n---\nend"
        for eol in ("\n", "\r\n"):
            for prefix in ("", "#!/usr/bin/env anix\n", "---\nx-case: {nested: [1, 2]}\n---\n",
                           "#!/usr/bin/env anix\n---\nx-extra: ok\n---\n"):
                with self.subTest(eol=eol, prefix=prefix):
                    raw = (prefix + "\n" + body + "\n\n").replace("\n", eol).encode()
                    self.agent.write_bytes(raw)
                    self.success()
                    ir = self.records(self.calls)[0]["ir"]
                    # RFC-ASSERT §3.2-01, §3.2-02, §3.2-03
                    self.assertEqual([r["text"] for r in ir if r.get("role") == "system"], [body])

    # RFC §3.2-05 — YAML 1.2 的布尔、空值、数值和块字符串进入实际 IR；缩进的 --- 不提前关闭 Frontmatter。
    def test_frontmatter_yaml_types_and_block_delimiter_reach_provider_ir(self):
        self.mask_contract_hook()
        frontmatter = (
            "#!/usr/bin/env anix\n---\n"
            "params:\n"
            "  legacy_words: [yes, no, on, off]\n"
            "  truth_values: [true, false, null, ~]\n"
            "  numbers: [0o12, 0xA, 12]\n"
            "  block: |-\n"
            "    first\n"
            "    ---\n"
            "    最后一行\n"
            "---\n\n正文\n"
        )
        self.agent.write_text(frontmatter)
        self.success("-q")
        request, = self.records(self.calls)
        header, *messages = request["ir"]
        # RFC-ASSERT §3.2-05
        self.assertEqual((header["params"], [row["text"] for row in messages if row.get("role") == "system"]),
                         ({"legacy_words": ["yes", "no", "on", "off"],
                           "truth_values": [True, False, None, None],
                           "numbers": [10, 10, 12], "block": "first\n---\n最后一行"}, ["正文"]))

    # RFC §3.2-07 — YAML 1.2 的 literal/folded 块各须遵守 strip、clip、keep，位置和物理行尾不能改变结果。
    # RFC §3.3-19 — 实际 header.params 保留 YAML 解析后的精确尾换行，正文与块内容保持独立。
    def test_frontmatter_block_chomping_is_independent_of_field_position(self):
        self.mask_contract_hook()
        for eol, style, trailing_blank, last_field in product(
            ("\n", "\r\n"), ("|-", "|", "|+", ">-", ">", ">+"), (0, 2), (True, False)
        ):
            with self.subTest(eol=eol, style=style, trailing_blank=trailing_blank, last_field=last_field):
                yaml = f"params:\n  note: {style}\n    first\n    最后\n" + "\n" * trailing_blank
                if not last_field:
                    yaml += "x-after: true\n"
                source = f"---\n{yaml}---\n\n正文\n"
                self.agent.write_bytes(source.replace("\n", eol).encode())
                self.success("-q")
                call, = self.records(self.calls)
                header, *messages = call["ir"]
                body = "first\n最后" if style.startswith("|") else "first 最后"
                breaks = {"-": 0, "+": 1 + trailing_blank}.get(style[-1], 1)
                # RFC-ASSERT §3.2-07, §3.3-19
                self.assertEqual((header["params"], [r["text"] for r in messages if r.get("role") == "system"]),
                                 ({"note": body + "\n" * breaks}, ["正文"]))

    # RFC §3.2-06 — 开始分隔必须位于首行或 shebang 后第一行；带同一行其它文字的 --- 是正文。
    def test_frontmatter_delimiter_must_stand_at_the_start_of_the_script(self):
        self.mask_contract_hook()
        for prefix, prompt in [
            ("", "--- ordinary text\nrest"),
            ("#!/usr/bin/env anix\n", "--- ordinary text\nrest"),
            ("\n", "---\nmodel: misleading\n---\nrest"),
            ("#!/usr/bin/env anix\n\n", "---\nmodel: misleading\n---\nrest"),
        ]:
            with self.subTest(prefix=prefix, prompt=prompt):
                self.agent.write_text(prefix + prompt)
                self.success("-q")
                call, = self.records(self.calls)
                # RFC-ASSERT §3.2-06
                self.assertEqual((call["model"], [row["text"] for row in call["ir"] if row.get("role") == "system"]),
                                 ("config-model", [prompt]))

    # RFC §3.2-04 — 无效 UTF-8、未闭合分隔、错误 YAML 与未定义字段分别导致静态失败。
    # RFC §3.4-01 — 解析失败发生在首次 WAL 写入与 Provider 调度之前，诊断写入 stderr。
    # RFC §5.4-06 — 语法和字段错误对外返回 EX_USAGE。
    def test_malformed_agent_stops_before_creating_wal_or_dispatching(self):
        for raw in (b"\xff", b"---\nname: foo", b"---\nname: [\n---\ntext", b"---\nxcase: 1\n---\ntext"):
            with self.subTest(raw=raw):
                self.agent.write_bytes(raw)
                r = self.invoke("-c", self.wal)
                # RFC-ASSERT §3.2-04, §3.4-01, §5.4-06
                self.assertEqual((r.returncode, bool(r.stderr), self.wal.exists(), self.calls.exists()),
                                 (2, True, False, False))

    # RFC §3.3-01 — Trace 使用文件 stem 作缺省名称，显式名称允许点、下划线和连字符，拒绝空格。
    def test_agent_name_is_visible_in_trace(self):
        for fields, name in [({}, "sample"), ({"name": "Az.0_9-x"}, "Az.0_9-x")]:
            self.script(fields)
            self.success()
            # RFC-ASSERT §3.3-01
            self.assertEqual({r["agent"] for r in self.records(self.trace)}, {name})
        self.script({"name": "not valid"})
        # RFC-ASSERT §3.3-01
        self.assertEqual(self.invoke().returncode, 2)

    # RFC §3.3-02 — provider 必须能从配置解析，按实际启动的可执行文件区分两个离线后端。
    # RFC §3.3-03 — model 不得为空，观察 Provider 实际收到的 ANIX_MODEL。
    # RFC §3.4-02 — 配置、frontmatter、环境和 CLI 四层逐层覆盖，各层保留时选择最高者。
    # RFC §3.1-14 — CLI 的 --provider 与 --model 覆盖脚本及环境，正确选择实际驱动。
    def test_provider_and_model_precedence_through_driver(self):
        for fm, env, cli, expected in [
            ({}, {}, [], ("first", "config-model")),
            ({"provider": "second", "model": "script"}, {}, [], ("second", "script")),
            ({"provider": "second", "model": "script"}, {"ANIX_PROVIDER": "first", "ANIX_MODEL": "env"},
             [], ("first", "env")),
            ({"provider": "second", "model": "script"}, {"ANIX_PROVIDER": "first", "ANIX_MODEL": "env"},
             ["--provider", "second", "--model", "cli"], ("second", "cli")),
        ]:
            with self.subTest(expected=expected):
                self.script(fm)
                self.env.update(env)
                self.success(*cli)
                call, = self.records(self.calls)
                # RFC-ASSERT §3.3-02, §3.3-03, §3.4-02, §3.1-14
                self.assertEqual((call["provider_bin"], call["model"]), expected)
        self.env.pop("ANIX_MODEL")
        self.env.pop("ANIX_PROVIDER")
        self.script({"provider": "unconfigured"})
        # RFC-ASSERT §3.3-02
        self.assertEqual(self.invoke().returncode, 2)
        self.script({"model": ""})
        # RFC-ASSERT §3.3-03
        self.assertEqual(self.invoke().returncode, 2)

    # RFC §3.3-04 — shell=none 清空 tools，启用 shell 时只公布一个工具。
    # RFC §3.3-05 — 默认工具名 shell，自定义名保留字母、下划线、连字符与数字；非法名称启动失败。
    # RFC §1.4-11 — 选择 none、默认 shell 或自定义工具名，Provider 实际收到的工具与三种声明相符。
    # RFC §8.1-01 — 对照实际请求的首行，核实协议版本、header 类型、工具和 cwd。
    # RFC §3.1-14 — CLI --shell 关闭工具或选择带参数的执行链，观察启动 Trace 与实际 Provider 工具列表。
    def test_shell_capability_changes_canonical_header(self):
        for fields, names in [({"shell": "none"}, []), ({"shell": "/bin/sh"}, ["shell"]),
                              ({"shell": "/bin/sh", "tool_name": "shell_test-2"}, ["shell_test-2"])]:
            self.script(fields)
            self.success()
            header = self.header()
            # RFC-ASSERT §3.3-04, §3.3-05, §8.1-01, §1.4-11
            self.assertEqual((header["type"], header["ir_version"], header["meta"]["cwd"],
                              [t["name"] for t in header["tools"]]), ("header", 1, str(self.root), names))
        self.script({"shell": "/bin/sh"})
        for configured, expected in (("none", []), ("/bin/sh -e", ["shell"])):
            self.success("--shell", configured)
            started, = [row for row in self.records(self.trace) if row["type"] == "run_start"]
            # RFC-ASSERT §3.1-14
            self.assertEqual((started["shell"], [tool["name"] for tool in self.header()["tools"]]),
                             (configured, expected))
        self.script({"tool_name": "dot.forbidden"})
        # RFC-ASSERT §3.3-05
        self.assertEqual(self.invoke().returncode, 2)

    # RFC §3.3-06 — 在真实管道上读取三种模式的 stdout，并检查错误枚举会在启动时拒绝。
    # RFC §3.3-11 — auto 输出 usage；explicit 与 -q 必须抑制 usage；拒绝未知 stderr 值。
    # RFC §3.1-17 — --stderr 两种取值覆盖脚本，-q 和 --quiet 的诊断结果与 explicit 相同。
    def test_output_and_stderr_enums_control_observable_streams(self):
        for mode, want in [("reply", b"answer"), ("explicit", b""), ("none", b"")]:
            self.script({"shell": "/bin/sh", "output": mode})
            r = self.success()
            # RFC-ASSERT §3.3-06
            self.assertEqual((r.stdout, self.header()["meta"]["output_mode"]), (want, mode))
        for mode, cli, want in [("auto", [], True), ("explicit", [], False), ("auto", ["-q"], False),
                                ("auto", ["--quiet"], False), ("auto", ["--stderr", "explicit"], False),
                                ("explicit", ["--stderr", "auto"], True)]:
            self.script({"stderr": mode})
            r = self.success(*cli)
            # RFC-ASSERT §3.3-11, §3.1-17
            self.assertEqual((b"[usage]" in r.stderr, self.header()["meta"]["stderr_mode"]),
                             (want, "auto" if want else "explicit"))
        self.script({"output": "other"})
        # RFC-ASSERT §3.3-06
        self.assertEqual(self.invoke().returncode, 2)
        self.script({"stderr": "other"})
        # RFC-ASSERT §3.3-11
        self.assertEqual(self.invoke().returncode, 2)

    # RFC §3.3-07 — 轮数默认 20，值 1 传入 turn_budget；零、负数、uint32 溢出均失败。
    # RFC §3.1-16 — CLI --max-turns 取代不同的脚本值并进入实发 IR。
    def test_turn_budget_bounds(self):
        for fields, want in [({}, 20), ({"max_turns": 1}, 1)]:
            self.script(fields)
            self.success()
            # RFC-ASSERT §3.3-07
            self.assertEqual(self.header()["meta"]["turn_budget"], want)
        for value in (0, -1, 2**32):
            self.script({"max_turns": value})
            # RFC-ASSERT §3.3-07
            self.assertEqual(self.invoke().returncode, 2)
        self.script({"max_turns": 7})
        self.success("--max-turns", "11")
        # RFC-ASSERT §3.1-16
        self.assertEqual(self.header()["meta"]["turn_budget"], 11)

    # RFC §3.3-08 — 在 1023/1024 处检查上下文最小值；禁用压缩时过大的实际输入直接熔断。
    # RFC §5.1-01 — 硬上限检查先于 Provider 推理；UTF-8 字节数高但字符数低的输入同样触发 124。
    # RFC §3.1-16 — CLI --max-tokens 提供较低上限时，--no-compact 在调度前返回 124。
    def test_context_minimum_and_hard_limit_before_dispatch(self):
        self.script({"max_tokens": 1023})
        # RFC-ASSERT §3.3-08
        self.assertEqual(self.invoke().returncode, 2)
        self.script({"max_tokens": 1024})
        self.success("--no-compact")
        r = self.invoke("--no-compact", args=("字" * 1200,))
        # RFC-ASSERT §3.3-08, §5.1-01
        self.assertEqual((r.returncode, self.calls.exists(), r.stdout), (124, False, b""))
        self.script({"max_tokens": 4096})
        self.success("--no-compact", args=("字" * 1200,))
        smaller = self.invoke("--max-tokens", "1024", "--no-compact", args=("字" * 1200,))
        # RFC-ASSERT §3.1-16
        self.assertEqual((smaller.returncode, self.calls.exists(), smaller.stdout), (124, False, b""))

    # RFC §3.3-09 — 省略或 0 时 IR 不含键；1 与上限减一逐字透传，等于或超出 max_tokens 时拒绝。
    # RFC §3.1-16 — CLI --max-output-tokens 取代脚本设置，Provider 收到新整数值。
    def test_output_token_limit_omission_and_boundaries(self):
        for value in (None, 0, 1, 1023, 1024, 1025):
            with self.subTest(value=value):
                fields = {"max_tokens": 1024}
                if value is not None:
                    fields["max_output_tokens"] = value
                self.script(fields)
                r = self.invoke()
                if value is not None and value >= 1024:
                    # RFC-ASSERT §3.3-09
                    self.assertEqual((r.returncode, self.calls.exists()), (2, False))
                else:
                    self.assertEqual(r.returncode, 0, r.stderr)
                    header = self.header()
                    # RFC-ASSERT §3.3-09
                    self.assertEqual(("max_output_tokens" in header, header.get("max_output_tokens")),
                                     (bool(value), value or None))
        self.script({"max_tokens": 1024, "max_output_tokens": 123})
        self.success("--max-output-tokens", "256")
        # RFC-ASSERT §3.1-16
        self.assertEqual(self.header()["max_output_tokens"], 256)

    # RFC §3.3-10 — 在相同输入下对照比例、绝对阈值、0、达到上限、超过上限和 --no-compact。
    # RFC §5.1-02 — 启用压缩时多一次 tools=[] 的摘要调用，推理恢复后重新公布 shell 工具。
    def test_compaction_threshold_controls_distinct_provider_calls(self):
        self.mask_contract_hook()
        for value, cli, expected in [(0.25, [], [[], ["shell"]]), (256, [], [[], ["shell"]]),
                                     (512, [], [["shell"]]), (0, [], [["shell"]]),
                                     (1024, [], [["shell"]]), (1025, [], [["shell"]]),
                                     (256, ["--no-compact"], [["shell"]])]:
            with self.subTest(value=value, cli=cli):
                self.script({"max_tokens": 1024, "shell": "/bin/sh", "compact_threshold": value})
                self.success(*cli, args=("x" * 950,))
                tools = [[t["name"] for t in call["ir"][0]["tools"]] for call in self.records(self.calls)]
                # RFC-ASSERT §3.3-10, §5.1-02
                self.assertEqual(tools, expected)

    # RFC §3.3-17 — 四种配置入口都应接受 uint32 最大整数，并因达到 max_tokens 禁用自动压缩。再加 1 超出整数类型，必须在创建 WAL 或调度 Provider 前退出 2。
    def test_absolute_compaction_threshold_requires_uint32_at_all_config_sources(self):
        self.mask_contract_hook()
        for source in ("config", "frontmatter", "environment", "command line"):
            for value in (2**32 - 1, 2**32):
                with self.subTest(source=source, value=value):
                    self.configure()
                    self.wal.unlink(missing_ok=True)
                    self.env.pop("ANIX_COMPACT_THRESHOLD", None)
                    fields = {"max_tokens": 1024}
                    options = []
                    if source == "config":
                        actual = self.config.read_text().replace("[defaults]\n", f"[defaults]\ncompact_threshold={value}\n", 1)
                        self.config.write_text(actual)
                    elif source == "frontmatter":
                        fields["compact_threshold"] = value
                    elif source == "environment":
                        self.env["ANIX_COMPACT_THRESHOLD"] = str(value)
                    else:
                        options.extend(("--compact-threshold", str(value)))
                    self.script(fields)
                    result = self.invoke("-q", "-c", self.wal, *options)
                    request_count = len(self.records(self.calls)) if self.calls.exists() else 0
                    # RFC-ASSERT §3.3-17
                    self.assertEqual((result.returncode, request_count, self.wal.exists()),
                                     (0, 1, True) if value < 2**32 else (2, 0, False), result.stderr)

    # RFC §3.3-12 — 脚本位于子目录时，相对 context 在 cwd 下产生可重放的 WAL。
    # RFC §3.4-03 — 环境空串与 CLI 空串分别压过脚本的 context，已有 WAL 字节保持不变。
    # RFC §3.1-12 — --context 路径覆盖脚本路径并持久化，-c 空串不读取既有历史或追加字节。
    def test_relative_context_and_explicit_stateless_overrides(self):
        self.script({"context": self.wal.name})
        self.success(args=("persisted",))
        before = self.wal.read_bytes()
        # RFC-ASSERT §3.3-12
        self.assertEqual(([r["text"] for r in self.records(self.wal) if r.get("role") == "user"],
                          (self.agent.parent / self.wal.name).exists()), (["persisted"], False))
        explicit = self.root / "cli context.wal"
        self.success("--context", explicit, args=("explicit context",))
        # RFC-ASSERT §3.1-12
        self.assertEqual(([r["text"] for r in self.records(explicit) if r.get("role") == "user"], self.wal.read_bytes()),
                         (["explicit context"], before))
        for cli, env in [([], ""), (["-c", ""], str(self.wal))]:
            self.env["ANIX_CONTEXT"] = env
            self.success(*cli, args=("memory-only",))
            ir = self.records(self.calls)[0]["ir"]
            # RFC-ASSERT §3.4-03, §3.1-12
            self.assertEqual((self.wal.read_bytes(), [r["text"] for r in ir if r.get("role") == "user"]),
                             (before, ["memory-only"]))

    # RFC §3.3-13 — Provider 请求保留未覆盖的键、数组、对象、布尔值、null 和普通字符串。
    # RFC §3.4-04 — 同名对象被高优先级整体替换，CLI、脚本和配置文件的独立键共存。
    # RFC §3.1-01 — --param 可重复，先尝试 JSON 字面量；非法 JSON 字面量按原字符串传递。
    def test_params_shallow_merge_with_typed_cli_values(self):
        self.configure(extra='[providers.first.params]\nfrom_config=42\nobj={old=1}\nui={old=2}')
        self.script({"params": {"obj": {"script": 7}, "ui": {"script": 8}, "list": [1, "two"]}})
        self.success("--param", 'obj={"cli":3}', "--param", "enable=false", "--param", "empty=null",
                     "--param", "label=plain text")
        # RFC-ASSERT §3.3-13, §3.4-04, §3.1-01
        self.assertEqual(self.header()["params"], {"from_config": 42, "obj": {"cli": 3}, "ui": {"script": 8},
                                                   "list": [1, "two"], "enable": False, "empty": None,
                                                   "label": "plain text"})

    # RFC §3.3-20 — 先验收合法字符串、显式 null 和字符串键；无法在 JSON 中无损表示的值不得以成功请求改写。
    def test_unrepresentable_provider_params_fail_without_mutating_the_wal(self):
        self.mask_contract_hook()
        self.configure(extra='[providers.first.params]\nfrom_config=["inf", "nan"]\n')
        self.agent.write_text('---\nparams:\n  probe: [".nan", null, {"1": string}]\n---\nprompt\n')
        self.success("-q", "-c", self.wal, "--param", "cli=NaN", args=("seed history",))
        # RFC-ASSERT §3.3-20
        self.assertEqual(self.header()["params"], {"from_config": ["inf", "nan"], "cli": "NaN",
                                                   "probe": [".nan", None, {"1": "string"}]})
        prefix = self.wal.read_bytes()

        configured_values = ("inf", "-inf", "nan", '{ nested = [inf, "inf", nan] }')
        script_values = (".nan", ".inf", "-.inf", '[.nan, ".nan", null]',
                         '{1: integer, "1": string}', '{"1": string, 1: integer}')
        cases = [("TOML", literal) for literal in configured_values] + [("YAML", literal) for literal in script_values]
        for source, literal in cases:
            with self.subTest(source=source, literal=literal):
                self.wal.write_bytes(prefix)
                if source == "TOML":
                    self.configure(extra=f"[providers.first.params]\nprobe={literal}\n")
                    self.script()
                else:
                    self.configure()
                    self.agent.write_text(f"---\nparams:\n  probe: {literal}\n---\nprompt\n")
                result = self.invoke("-q", "-c", self.wal, args=("invalid turn",))
                dispatched = self.calls.exists()
                received = self.header().get("params") if dispatched else None
                # RFC-ASSERT §3.3-20
                self.assertEqual((result.returncode != 0, dispatched, self.wal.read_bytes() == prefix),
                                 (True, False, True), (received, result.stderr))

    # RFC §3.4-31 — 逐轮更换 Provider 来源，同名对象整体覆盖，低层配置只从最终选中驱动的表读取。
    # RFC §5.2-15 — 复用同一 WAL，逐轮修改脚本正文，实际请求仍使用初始冻结内容并重放已提交输入。
    def test_provider_specific_params_follow_route_when_resuming_one_wal(self):
        self.mask_contract_hook()
        self.configure(extra=(
            '[providers.first.params]\nfirst_only="a"\nsettings={first=1}\n'
            '[providers.second.params]\nsecond_only="b"\nsettings={second=2}\n'
        ))
        scripted = {"provider": "second", "params": {"settings": {"frontmatter": 3}, "script_only": True}}
        cases = (
            ("config", {}, None, (), "first", {"first_only": "a", "settings": {"first": 1}}),
            ("frontmatter", scripted, None, (), "second",
             {"second_only": "b", "script_only": True, "settings": {"frontmatter": 3}}),
            ("environment", scripted, "first", (), "first",
             {"first_only": "a", "script_only": True, "settings": {"frontmatter": 3}}),
            ("command line", scripted, "first", ("--provider", "second", "--param", 'settings={"cli":4}',
                                                   "--param", "cli_only=null"), "second",
             {"second_only": "b", "script_only": True, "settings": {"cli": 4}, "cli_only": None}),
        )
        inputs = []
        prefix = b""
        for source, fields, env_provider, options, provider, params in cases:
            with self.subTest(source=source):
                self.script(fields, prompt=f"prompt from {source}")
                if env_provider is None:
                    self.env.pop("ANIX_PROVIDER", None)
                else:
                    self.env["ANIX_PROVIDER"] = env_provider
                inputs.append(f"turn from {source}")
                self.success("-q", "-c", self.wal, *options, args=(inputs[-1],))
                call, = self.records(self.calls)
                header, *messages = call["ir"]
                # RFC-ASSERT §3.4-31
                self.assertEqual((call["provider_bin"], header["params"]), (provider, params))
                current = self.wal.read_bytes()
                # RFC-ASSERT §5.2-15
                self.assertEqual((current.startswith(prefix),
                                  [r["text"] for r in messages if r.get("role") == "system"],
                                  [r["text"] for r in messages if r.get("role") == "user"]),
                                 (True, ["prompt from config"], inputs))
                prefix = current

    # RFC §3.3-14 — 省略所有来源的 max_tokens，短请求读实际水位上限；超过 128000 的输入应在禁用压缩时退出 124。
    def test_builtin_context_cap_matches_reported_and_enforced_default(self):
        with self.subTest(observation="reported"):
            self.success("--no-compact")
            end, = [e for e in self.records(self.trace) if e["type"] == "run_end"]
            # RFC-ASSERT §3.3-14
            self.assertEqual(end["context"]["max_tokens"], 128000)
        with self.subTest(observation="enforced"):
            r = self.invoke("--no-compact", args=(), stdin=b"x" * 390000)
            # RFC-ASSERT §3.3-14
            self.assertEqual((r.returncode, self.calls.exists()), (124, False))

    # RFC §3.3-04 — 所有来源省略 shell 时，安装态 PATH 可找到默认 msh，IR 公布 shell 工具。
    # RFC §R3-12 — 缺省 Shell 选择为 msh，实际运行启动 Trace 与 Provider 的工具声明互相印证。
    # RFC §3.3-06 — 省略 output 的请求声明 reply，并将最终回答交付至 stdout。
    # RFC §3.3-11 — 省略 stderr 时在 Provider 实际收到的 IR 中声明 auto。
    # RFC §3.1-15 — 省略全部输出配置时，实际 IR 为 reply 并交付最终回复。
    def test_unconfigured_shell_output_and_stderr_defaults_reach_the_provider(self):
        msh = self.root / "msh"
        msh.write_text("#!/bin/sh\nexit 0\n")
        msh.chmod(0o700)
        self.env["PATH"] = str(self.root) + ":" + self.env["PATH"]
        self.config.write_text(self.config.read_text().replace('shell="none"\n', ''))
        result = self.success()
        header = self.header()
        start, = [e for e in self.records(self.trace) if e["type"] == "run_start"]
        # RFC-ASSERT §3.3-04, §3.3-06, §3.3-11, §3.1-15, §R3-12
        self.assertEqual((start["shell"], [tool["name"] for tool in header["tools"]], header["meta"]["output_mode"],
                          header["meta"]["stderr_mode"], result.stdout), ("msh", ["shell"], "reply", "auto", b"answer"))
