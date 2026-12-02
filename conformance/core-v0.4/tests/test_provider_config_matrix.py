"""Compare CLI configuration with the bytes and environment seen by a native offline driver."""
from decimal import Decimal
from itertools import product
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


LAYERS = ("file", "script", "env", "cli")
MODES = ("oneshot", "coprocess", "oneshot", "coprocess")


class ProviderConfigMatrix(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        builds = tempfile.TemporaryDirectory()
        cls.addClassCleanup(builds.cleanup)
        cls.drivers = Path(builds.name).resolve()
        suffix = ".exe" if os.name == "nt" else ""
        source = Path(__file__).resolve().parents[1] / "fixtures/record_provider.rs"
        binary = cls.drivers / ("file" + suffix)
        subprocess.run(["rustc", "--edition=2021", "-Dwarnings", "-o", binary, source],
                       cwd=cls.drivers, check=True, timeout=90)
        for route in LAYERS[1:]:
            shutil.copy2(binary, cls.drivers / (route + suffix))

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.agent = self.root / "config.agent"
        self.agent.write_text("fixture")
        self.config = self.root / "config.toml"
        self.wal = self.root / "history.wal"
        self.env = {key: os.environ[key] for key in ("SystemRoot", "PATH") if key in os.environ}
        self.env.update(HOME=str(self.root), USERPROFILE=str(self.root), TEMP=str(self.root), TMP=str(self.root),
                        XDG_CONFIG_HOME=str(self.root / "config"), XDG_RUNTIME_DIR=str(self.root / "run"),
                        ANIX_CONFIG=str(self.config))
        settings = ['[defaults]', 'provider="file"', 'model="model-file"', 'shell="none"']
        for number, (route, mode) in enumerate(zip(LAYERS, MODES)):
            driver = self.drivers / (route + (".exe" if os.name == "nt" else ""))
            key_env = "FIXTURE_KEY_" + route.upper()
            self.env[key_env] = "test-" + route
            settings.extend([f'[providers.{route}]', f'bin={json.dumps(str(driver))}', f'mode="{mode}"',
                             f'base_url="http://127.0.0.1/{route}"', f'api_key_env="{key_env}"',
                             f'timeout_sec={20 + number}', f'[providers.{route}.params]',
                             f'only_{route}="defined here"', 'replace={from_file=1}'])
        self.config.write_text("\n".join(settings) + "\n")
        self.config.chmod(0o600)

    def run_cli(self, label, *options, env=None):
        # Each run gets its own evidence directory, including runs rejected before dispatch.
        cwd = self.root / label
        cwd.mkdir()
        return subprocess.run([os.environ["ANIX_RFC_BINARY"], *options, self.agent, "--", "input"],
                              cwd=cwd, env=self.env if env is None else env, stdin=subprocess.DEVNULL,
                              capture_output=True, timeout=12)

    def header(self, label, mode):
        rows = [json.loads(line, parse_float=Decimal)
                for line in (self.root / label / "wire").read_bytes().splitlines()]
        if mode == "coprocess":
            request, = rows
            return request["header"]
        header, = [row for row in rows if row.get("type") == "header"]
        return header

    # RFC §3.4-33 — 独立选择 provider 和 model 的最高配置层，跑全 4×4 组合；从实际被启动的程序和 ANIX_MODEL 还原选择。
    # RFC §8.2-31 — 四个驱动的地址、合成凭据、超时和传输模式各自绑定；模型来自另一层时也须成组交给同一实际驱动。
    # RFC §3.3-21 — 每次只取所选驱动的默认 params，Frontmatter 和 CLI 的不同键保留，同键对象整项替换。
    def test_provider_and_model_layers_are_independent_at_the_wire(self):
        for route_rank, model_rank in product(range(4), repeat=2):
            route, model_layer = LAYERS[route_rank], LAYERS[model_rank]
            with self.subTest(provider_layer=route, model_layer=model_layer):
                fields = {"params": {"agent_only": False, "replace": {"from_agent": 2}}}
                env = dict(self.env)
                args = ["-q", "--param", 'replace={"from_cli":3}']
                for key, rank, values in (("provider", route_rank, LAYERS),
                                          ("model", model_rank, ["model-" + layer for layer in LAYERS])):
                    if rank >= 1:
                        fields[key] = values[1]
                    if rank >= 2:
                        env["ANIX_" + key.upper()] = values[2]
                    if rank == 3:
                        args.extend(["--" + key, values[3]])
                self.agent.write_text("---\n" + json.dumps(fields) + "\n---\nfixture")
                label = route + "-" + model_layer
                result = self.run_cli(label, *args, env=env)
                self.assertEqual(result.returncode, 0, result.stderr)
                observed = dict(line.split("=", 1) for line in (self.root / label / "provider-env").read_text().splitlines())
                # RFC-ASSERT §3.4-33
                self.assertEqual(((self.root / label / "driver").read_text(), observed["ANIX_MODEL"]),
                                 (route, "model-" + model_layer))
                # RFC-ASSERT §8.2-31
                self.assertEqual((observed["ANIX_PROVIDER_MODE"], observed["ANIX_PROVIDER_BASE_URL"],
                                  observed["ANIX_PROVIDER_API_KEY"], observed["ANIX_PROVIDER_TIMEOUT_SEC"]),
                                 (MODES[route_rank], "http://127.0.0.1/" + route, "test-" + route, str(20 + route_rank)))
                # RFC-ASSERT §3.3-21
                self.assertEqual(self.header(label, MODES[route_rank])["params"],
                                 {"only_" + route: "defined here", "agent_only": False, "replace": {"from_cli": 3}})

    # RFC §3.1-27 — 两种传输均以首个等号分隔键值；验证合法 JSON 与相似的非法文本、空值、嵌套转义和有符号/无符号边界。
    def test_cli_param_literal_and_string_boundaries_in_both_modes(self):
        literals = {"bare": "x=y=z", "leading": "001", "trailing": " true! ", "empty": "",
                    "zero": "0", "flag": "false", "nothing": "null", "quoted": '"true"',
                    "nested": r'{"array":["\u0000","雪=水",true,null]}', "padded": "  [1,2]  ",
                    "large": "9007199254740993", "max": "18446744073709551615", "min": "-9223372036854775808",
                    "quoted_large": '"18446744073709551617"'}
        expected = {"bare": "x=y=z", "leading": "001", "trailing": " true! ", "empty": "",
                    "zero": 0, "flag": False, "nothing": None, "quoted": "true",
                    "nested": {"array": ["\x00", "雪=水", True, None]}, "padded": [1, 2],
                    "large": 9007199254740993, "max": 18446744073709551615, "min": -9223372036854775808,
                    "quoted_large": "18446744073709551617"}
        for route, mode in zip(LAYERS[:2], MODES[:2]):
            with self.subTest(mode=mode):
                args = [arg for key, value in literals.items() for arg in ("--param", key + "=" + value)]
                result = self.run_cli(route, "--provider", route, *args)
                self.assertEqual(result.returncode, 0, result.stderr)
                observed = self.header(route, mode)["params"]
                # Compare JSON types too: Python considers False equal to 0.
                # RFC-ASSERT §3.1-27
                self.assertEqual({k: observed[k] for k in literals}, expected)
                # RFC-ASSERT §3.1-27
                self.assertEqual((observed["flag"] is False, isinstance(observed["zero"], bool),
                                  observed["nested"]["array"][2] is True), (True, False, True))

    # RFC §3.3-22 — 记录驱动 stdin 原字节并以十进制定点数解码；超范围整数如果以数值交付，不能与相邻整数合并为同一值。
    # RFC §3.1-28 — 未规定的数值范围可在写 WAL 前拒绝，或按 CLI 规则回退整个原始字符串；覆盖数组和标量两种参数。
    def test_wide_integer_params_keep_their_values_at_the_provider_boundary(self):
        pairs = ((2**64, 2**64 + 1), (-2**63 - 1, -2**63 - 2))
        for route, mode in zip(LAYERS[:2], MODES[:2]):
            for side, pair in zip(("positive", "negative"), pairs):
                label = route + "-" + side
                with self.subTest(mode=mode, range=side):
                    seed = self.run_cli(label + "-seed", "--provider", route, "-c", self.wal)
                    self.assertEqual(seed.returncode, 0, seed.stderr)
                    before = self.wal.read_bytes()
                    scalar, array = str(pair[1]), json.dumps(pair)
                    result = self.run_cli(label, "-c", self.wal, "--provider", route,
                                          "--param", "scalar=" + scalar, "--param", "array=" + array)
                    wire = self.root / label / "wire"
                    # A rejected literal must have no external effect. An accepted literal can also
                    # fall back to its entire original string; a different numeric value loses data.
                    # RFC-ASSERT §3.1-28
                    self.assertIn(result.returncode, (0, 2), result.stderr)
                    if result.returncode == 2:
                        observed = ((self.root / label / "driver").exists(), wire.exists(),
                                    self.wal.read_bytes() == before, bool(result.stderr))
                        preserved = observed == (False, False, True, True)
                    else:
                        header = self.header(label, mode)["params"]
                        observed = (header["scalar"], header["array"])
                        preserved = observed[0] in (pair[1], scalar) and observed[1] in (list(pair), array)
                    # RFC-ASSERT §3.3-22
                    self.assertTrue(preserved, (pair, observed, result.stderr))

    # RFC §3.1-29 — #27 的三个入口均验实际结果。冲突被拒须先于 WAL 和驱动；获准时 -q 与 --quiet 对同一排列等价，stderr 与 IR 一致。
    # RFC §3.4-34 — 同层重复 k 的裁决仍待明确；两种排列都检查有效值来自 CLI，低层默认值不得胜出或混入。
    def test_duplicate_cli_options_report_their_actual_resolution_without_partial_startup(self):
        seed = self.run_cli("seed", "-c", self.wal)
        self.assertEqual(seed.returncode, 0, seed.stderr)
        by_source = {}
        for source, script in (("plain", "fixture"), ("frontmatter", "---\nparams: {k: from-script}\n---\nfixture")):
            self.agent.write_text(script)
            aliases = {}
            observations = {}
            for label, options in (
                ("q-first", ["-q", "--stderr", "auto"]), ("quiet-first", ["--quiet", "--stderr", "auto"]),
                ("q-last", ["--stderr", "auto", "-q"]), ("quiet-last", ["--stderr", "auto", "--quiet"]),
                ("explicit-auto", ["--stderr", "explicit", "--stderr", "auto"]),
                ("auto-explicit", ["--stderr", "auto", "--stderr", "explicit"]),
                ("one-two", ["--param", "k=one", "--param", "k=two"]),
                ("two-one", ["--param", "k=two", "--param", "k=one"]),
            ):
                with self.subTest(source=source, options=options):
                    run = source + "-" + label
                    before = self.wal.read_bytes()
                    result = self.run_cli(run, "-c", self.wal, *options)
                    if result.returncode == 0:
                        header = self.header(run, "oneshot")
                        mode, value = header["meta"]["stderr_mode"], header["params"].get("k")
                        valid = (mode in ("auto", "explicit") and (b"[usage]" in result.stderr) == (mode == "auto")
                                 and result.stdout == b"fixture reply" and self.wal.read_bytes().startswith(before))
                    else:
                        mode, value = None, None
                        valid = (result.returncode == 2 and bool(result.stderr) and not (self.root / run / "driver").exists()
                                 and self.wal.read_bytes() == before)
                    # RFC-ASSERT §3.1-29
                    self.assertTrue(valid, (options, result.returncode, result.stderr, mode))
                    if "--param" in options:
                        # RFC-ASSERT §3.4-34
                        self.assertTrue(result.returncode == 2 or value in ("one", "two"), (options, value))
                    aliases[label] = (result.returncode, mode)
                    observations[label] = value if "--param" in options and result.returncode == 0 else (mode or result.returncode)
            # RFC-ASSERT §3.1-29
            self.assertEqual((aliases["q-first"], aliases["q-last"]), (aliases["quiet-first"], aliases["quiet-last"]))
            by_source[source] = observations
            print(f"duplicate CLI observations ({source}) " + json.dumps(observations, sort_keys=True), flush=True)
        if by_source["plain"] == by_source["frontmatter"]:
            by_source = {"两种脚本": by_source["plain"]}
        self.issue_observations = {27: "同层冲突规则待 RFC 明确。 " + "。 ".join(
            source + " " + ", ".join(f"{k}={v}" for k, v in observed.items()) for source, observed in by_source.items())}

    # RFC §3.3-24 — 在同一份配置和阈值 1 下分别禁用和启用自动压缩；核对真实驱动调用顺序、WAL 中 checkpoint 数量及原字节前缀。
    # RFC §7.1-09 — 摘要和正常推理各用独立驱动并互换传输模式。逐字读取含空格和非 ASCII 文件名中的提示，检查其只出现在摘要请求中。
    def test_native_compaction_routes_the_file_prompt_only_to_its_selected_transport(self):
        original = self.config.read_text()
        prompt = "  只供摘要\n保留这里的空白\t"
        filename = "summary 提示.txt"
        (self.root / filename).write_bytes(prompt.encode())
        hook = self.root / "hooks/pre-context.d"
        hook.mkdir(parents=True)
        (hook / "00-posix-runtime").touch()
        for normal, compact in (("file", "script"), ("script", "file")):
            with self.subTest(normal_driver=normal, compact_driver=compact):
                self.config.write_text(original + f'[compact]\nprovider="{compact}"\nprompt_file="~/{filename}"\n',
                                       encoding="utf-8")
                wal = self.root / (normal + ".wal")
                options = ("-q", "-c", wal, "--provider", normal, "--compact-threshold", "1")
                seed = "disabled-" + normal
                disabled = self.run_cli(seed, *options, "--no-compact")
                self.assertEqual(disabled.returncode, 0, disabled.stderr)
                before = wal.read_bytes()
                first_wire = [json.loads(line) for line in (self.root / seed / "wire").read_bytes().splitlines()]
                initial = first_wire[0]["messages"] if normal == "script" else first_wire[1:]
                # RFC-ASSERT §3.3-24
                self.assertEqual(((self.root / seed / "driver-invocations").read_text().splitlines(), [m["text"] for m in initial],
                                  [r for r in map(json.loads, before.splitlines()) if r["type"] == "checkpoint"]),
                                 ([normal], ["fixture", "input"], []))
                label = "enabled-" + normal
                enabled = self.run_cli(label, *options)
                self.assertEqual(enabled.returncode, 0, enabled.stderr)
                captured = [json.loads(line) for line in (self.root / label / "wire").read_bytes().splitlines()]
                # Each process serves one request. The coprocess writes a single envelope to
                # the wire log, while the oneshot contributes a header and one line per message.
                if compact == "script":
                    envelope, oneshot = captured[0], captured[1:]
                else:
                    envelope, oneshot = captured[-1], captured[:-1]
                self.assertEqual((envelope["type"], envelope["ir_version"], oneshot[0]["type"], oneshot[0]["ir_version"]),
                                 ("request", 1, "header", 1))
                coprocess = [envelope["header"], *envelope["messages"]]
                summary, ordinary = (coprocess, oneshot) if compact == "script" else (oneshot, coprocess)
                records = [json.loads(line) for line in wal.read_bytes().splitlines()]
                checkpoints = [r for r in records if r["type"] == "checkpoint"]
                # RFC-ASSERT §3.3-24
                self.assertEqual(((self.root / label / "driver-invocations").read_text().splitlines(),
                                  len(checkpoints), wal.read_bytes().startswith(before)), ([compact, normal], 1, True))
                # RFC-ASSERT §7.1-09
                self.assertEqual((summary[0]["tools"], summary[-1]["role"], summary[-1]["text"],
                                  [m["text"] for m in ordinary[1:]], enabled.stdout),
                                 ([], "user", prompt, ["fixture", "<checkpoint>\nfixture reply\n</checkpoint>"],
                                  b"fixture reply"))
                self.assertNotIn(prompt, [r.get("text") for r in records])

    # RFC §3.1-30 — 参数列表中只有一项缺少等号或键，交换它与合法项的位置；整次配置应在调用驱动前失败。
    # RFC §3.3-23 — CLI 选中未定义 Provider 或空模型时，即使较低层可用也应报错；新 WAL 不创建，已有历史不改变。
    def test_invalid_winning_options_stop_before_provider_dispatch_or_wal_creation(self):
        self.agent.write_text("---\nprovider: script\nmodel: valid-script-model\n---\nfixture")
        seed = self.run_cli("seed", "-q", "-c", self.wal)
        self.assertEqual(seed.returncode, 0, seed.stderr)
        original = self.wal.read_bytes()
        malformed = {
            "missing-equals-first": ["--param", "broken", "--param", "kept=2"],
            "missing-equals-last": ["--param", "kept=2", "--param", "broken"],
            "empty-key-first": ["--param", "=2", "--param", "kept=2"],
            "empty-key-last": ["--param", "kept=2", "--param", "=2"],
        }
        for label, options in {**malformed, "unknown-provider": ["--provider", "absent"],
                               "empty-model": ["--model", ""]}.items():
            for existing in (False, True):
                with self.subTest(label=label, existing=existing):
                    run = f"{label}-{existing}"
                    wal = self.wal if existing else self.root / (run + ".wal")
                    result = self.run_cli(run, "-c", wal, *options)
                    evidence = self.root / run
                    # RFC-ASSERT §3.1-30, §3.3-23
                    self.assertEqual((result.returncode, bool(result.stderr), result.stdout,
                                      (evidence / "driver").exists(), (evidence / "wire").exists(),
                                      wal.read_bytes() if wal.exists() else None),
                                     (2, True, b"", False, False, original if existing else None), result.stderr)
